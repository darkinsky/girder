//! Cached model-request images (`readImageRequest` / `request-image-v7`).
//!
//! A route picks a maximum width, height, hard byte cap, and preferred byte target. The stored
//! normalized image is reused when it already fits. Otherwise it is re-encoded through the same
//! quality ladder as normalization, then shrunk by at least `minShrinkFactor` (default 1.1) with
//! `byteHeadroom` (default 0.95) until the hard cap holds or the image is 1×1.
//!
//! Variants are cached under `{attachment root}/request-images/<prefix>/<hash>`. Identical
//! in-flight requests share one encode and its in-memory result. At most two encodes run at once,
//! and the cap is eight.
//!
//! Encoded bytes are not Sharp-identical. Lossy WebP uses libwebp with Sharp's effort 0
//! (`method = 0`); JPEG uses the `image` crate's baseline encoder, which cannot select Sharp's
//! 4:2:0 chroma or Huffman optimisation. The ladder, the shrink rule, and the cache identity
//! match; the digest does not.

use std::collections::HashMap;
use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use super::normalize::{self, NormalizationPolicy};
use super::{AttachmentError, DecodedImage};

/// Transform version included in every cache identity.
pub const REQUEST_IMAGE_TRANSFORM_VERSION: &str = "request-image-v7";

/// Minimum long-edge shrink divisor after an encoding misses the hard byte cap.
pub const DEFAULT_REQUEST_IMAGE_MIN_SHRINK_FACTOR: f64 = 1.1;

/// Fraction of the hard byte cap used to estimate the next size.
pub const DEFAULT_REQUEST_IMAGE_BYTE_HEADROOM: f64 = 0.95;

/// Simultaneous native image transformations.
pub const DEFAULT_IMAGE_COMPRESSION_CONCURRENCY: usize = 2;

/// Upper bound on [`DEFAULT_IMAGE_COMPRESSION_CONCURRENCY`].
pub const MAX_IMAGE_COMPRESSION_CONCURRENCY: usize = 8;

/// Route-chosen request target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageRequestTarget {
    /// Maximum request width. Byte-limit enforcement can go smaller.
    pub width: u64,
    /// Maximum request height. Byte-limit enforcement can go smaller.
    pub height: u64,
    /// Hard encoded-byte cap. A successful result never exceeds it.
    pub max_image_bytes: u64,
    /// Preferred encoded size, no greater than `max_image_bytes`.
    ///
    /// Missing this target lowers quality. It does not, by itself, reduce resolution.
    pub image_target_bytes: u64,
}

/// Shrink controls recorded in the variant identity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResizePolicy {
    /// Minimum divisor of the long edge. Must be greater than one.
    pub min_shrink_factor: f64,
    /// Fraction of the hard cap used to estimate the next size, in `(0, 1]`.
    pub byte_headroom: f64,
}

impl Default for ResizePolicy {
    fn default() -> Self {
        Self {
            min_shrink_factor: DEFAULT_REQUEST_IMAGE_MIN_SHRINK_FACTOR,
            byte_headroom: DEFAULT_REQUEST_IMAGE_BYTE_HEADROOM,
        }
    }
}

/// One cached request version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestImage {
    /// `sha256:` digest of the transform descriptor.
    pub variant_id: String,
    /// Attachment the version was derived from.
    pub attachment_id: String,
    /// Encoded request bytes.
    pub data: Vec<u8>,
    /// Media type of `data`.
    pub media_type: String,
    /// Encoded width.
    pub width: u64,
    /// Encoded height.
    pub height: u64,
    /// Whether the encoded bytes still carry alpha.
    pub has_alpha: bool,
}

/// Reads or builds one request image.
///
/// # Errors
///
/// Returns [`AttachmentError::InvalidStorageId`] for a non-positive target,
/// [`AttachmentError::RequestTooLarge`] when 1×1 still exceeds the hard cap, and a write or decode
/// error when the raster cannot be produced.
pub fn read_request_image(
    cache_root: &Path,
    attachment_id: &str,
    stored: &DecodedImage,
    target: &ImageRequestTarget,
    policy: &ResizePolicy,
    cancelled: &dyn Fn() -> bool,
) -> Result<RequestImage, AttachmentError> {
    validate_target(target)?;
    validate_policy(policy)?;
    let variant_id = request_image_variant_id(attachment_id, target, policy);
    let key = variant_id.clone();
    let cache_root = cache_root.to_path_buf();
    let attachment_id = attachment_id.to_owned();
    let stored = stored.clone();
    let target = *target;
    let policy = *policy;
    share_inflight(key, cancelled, move |stop| {
        produce_request(
            &cache_root,
            &attachment_id,
            &stored,
            &target,
            &policy,
            stop,
            &variant_id,
        )
    })
}

fn produce_request(
    cache_root: &Path,
    attachment_id: &str,
    stored: &DecodedImage,
    target: &ImageRequestTarget,
    policy: &ResizePolicy,
    cancelled: &dyn Fn() -> bool,
    variant_id: &str,
) -> Result<RequestImage, AttachmentError> {
    if cancelled() {
        return Err(cancelled_error());
    }
    let facts = normalize::normalize_image(
        &stored.data,
        &stored.media_type,
        stored.width.unwrap_or(0),
        stored.height.unwrap_or(0),
        &NormalizationPolicy {
            // Inspect by normalizing under a budget that keeps an already-clean image intact.
            max_pixels: u64::MAX / 4,
            max_dimension: u64::MAX / 4,
            max_bytes: u64::MAX / 4,
        },
    )
    .map_err(|_| AttachmentError::NotAnImage)?;
    // `normalize_image` may re-encode. The request pipeline must start from the stored bytes and
    // their real dimensions, so re-read facts without trusting a re-encode. `inspect` is not public;
    // dimensions on the stored image are authoritative when present, otherwise the normalized pass
    // above is only used when the source already passes through (identical bytes).
    let (width, height, has_alpha) = if facts.data == stored.data {
        (
            facts.width,
            facts.height,
            alpha_of(&stored.data, &stored.media_type),
        )
    } else {
        let width = stored.width.unwrap_or(facts.width);
        let height = stored.height.unwrap_or(facts.height);
        (width, height, alpha_of(&stored.data, &stored.media_type))
    };
    let hash = variant_id
        .strip_prefix("sha256:")
        .unwrap_or(variant_id)
        .to_owned();
    let path = cache_path(cache_root, &hash);
    if let Some(cached) = read_cached(&path, target, has_alpha) {
        return Ok(RequestImage {
            variant_id: variant_id.to_owned(),
            attachment_id: attachment_id.to_owned(),
            data: cached.data,
            media_type: cached.media_type,
            width: cached.width,
            height: cached.height,
            has_alpha: cached.has_alpha,
        });
    }
    if cancelled() {
        return Err(cancelled_error());
    }
    let created = create_request(stored, width, height, has_alpha, target, policy, cancelled)?;
    let version = if created.data == stored.data {
        created
    } else {
        verify_request(created, has_alpha)?
    };
    if version.data != stored.data {
        write_cached(cache_root, &path, &version.data)?;
    }
    Ok(RequestImage {
        variant_id: variant_id.to_owned(),
        attachment_id: attachment_id.to_owned(),
        has_alpha: version.has_alpha,
        media_type: version.media_type,
        width: version.width,
        height: version.height,
        data: version.data,
    })
}

struct Encoded {
    data: Vec<u8>,
    media_type: String,
    width: u64,
    height: u64,
    has_alpha: bool,
}

fn create_request(
    stored: &DecodedImage,
    width: u64,
    height: u64,
    has_alpha: bool,
    target: &ImageRequestTarget,
    policy: &ResizePolicy,
    cancelled: &dyn Fn() -> bool,
) -> Result<Encoded, AttachmentError> {
    if target.width >= width
        && target.height >= height
        && u64::try_from(stored.data.len()).unwrap_or(u64::MAX) <= target.image_target_bytes
    {
        return Ok(Encoded {
            data: stored.data.clone(),
            media_type: stored.media_type.clone(),
            width,
            height,
            has_alpha,
        });
    }
    let decoded = decode_source(stored)?;
    let mut dimensions = normalize::long_edge_dimensions(
        width,
        height,
        if width >= height {
            target.width
        } else {
            target.height
        },
    );
    if dimensions.0 > target.width || dimensions.1 > target.height {
        dimensions = normalize::request_image_dimensions_box(
            width,
            height,
            None,
            Some(target.width),
            Some(target.height),
        );
    }
    // One encode per shared flight. The gate is a no-op outside the singleflight test.
    enter_encode_for_tests();
    loop {
        if cancelled() {
            return Err(cancelled_error());
        }
        let resized = resize_source(&decoded, dimensions.0, dimensions.1);
        let encoded = normalize::encode_ladder(&resized, has_alpha, target.image_target_bytes)
            .map_err(|error| AttachmentError::WriteFailed {
                reason: error.message,
            })?;
        if u64::try_from(encoded.data.len()).unwrap_or(u64::MAX) <= target.max_image_bytes {
            return Ok(Encoded {
                has_alpha,
                data: encoded.data,
                media_type: encoded.media_type,
                width: encoded.width,
                height: encoded.height,
            });
        }
        let long_edge = encoded.width.max(encoded.height);
        if long_edge <= 1 {
            return Err(AttachmentError::RequestTooLarge {
                limit: target.max_image_bytes,
            });
        }
        #[allow(
            clippy::cast_precision_loss,
            reason = "byte counts in this loop stay below 2^53"
        )]
        let divisor = policy.min_shrink_factor.max(
            ((encoded.data.len() as f64) / (policy.byte_headroom * target.max_image_bytes as f64))
                .sqrt(),
        );
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the next edge is a positive pixel count below 2^53"
        )]
        let next_edge = 1.max((long_edge - 1).min((long_edge as f64 / divisor).floor() as u64));
        dimensions = normalize::long_edge_dimensions(width, height, next_edge);
    }
}

fn decode_source(stored: &DecodedImage) -> Result<image::DynamicImage, AttachmentError> {
    let format = match stored.media_type.as_str() {
        "image/png" => image::ImageFormat::Png,
        "image/jpeg" => image::ImageFormat::Jpeg,
        "image/webp" => image::ImageFormat::WebP,
        "image/gif" => image::ImageFormat::Gif,
        _ => return Err(AttachmentError::NotAnImage),
    };
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&stored.data));
    reader.set_format(format);
    reader.no_limits();
    reader.decode().map_err(|_| AttachmentError::NotAnImage)
}

fn resize_source(image: &image::DynamicImage, width: u64, height: u64) -> image::DynamicImage {
    let target_w = u32::try_from(width).unwrap_or(u32::MAX);
    let target_h = u32::try_from(height).unwrap_or(u32::MAX);
    if image.width() == target_w && image.height() == target_h {
        return image.clone();
    }
    image.resize_exact(target_w, target_h, image::imageops::FilterType::Lanczos3)
}

fn verify_request(image: Encoded, expected_alpha: bool) -> Result<Encoded, AttachmentError> {
    let normalized = normalize::normalize_image(
        &image.data,
        &image.media_type,
        image.width,
        image.height,
        &NormalizationPolicy {
            max_pixels: u64::MAX / 4,
            max_dimension: u64::MAX / 4,
            max_bytes: u64::MAX / 4,
        },
    )
    .map_err(|_| AttachmentError::WriteFailed {
        reason: "Encoded model-request image does not match its verified 8-bit sRGB metadata."
            .to_owned(),
    })?;
    if normalized.data != image.data
        || normalized.width != image.width
        || normalized.height != image.height
        || normalized.media_type != image.media_type
    {
        return Err(AttachmentError::WriteFailed {
            reason: "Encoded model-request image does not match its verified 8-bit sRGB metadata."
                .to_owned(),
        });
    }
    let alpha_ok = !expected_alpha
        || alpha_of(&image.data, &image.media_type)
        || image.media_type == "image/webp";
    if !alpha_ok {
        return Err(AttachmentError::WriteFailed {
            reason: "Encoded model-request image does not match its verified 8-bit sRGB metadata."
                .to_owned(),
        });
    }
    Ok(Encoded {
        has_alpha: alpha_of(&image.data, &image.media_type)
            || (expected_alpha && image.media_type == "image/webp"),
        ..image
    })
}

fn alpha_of(data: &[u8], media_type: &str) -> bool {
    match media_type {
        "image/png" => png_alpha(data),
        "image/webp" => webp_alpha(data),
        "image/gif" => data
            .windows(4)
            .any(|window| window[0] == 0x21 && window[1] == 0xf9 && window[3] & 1 == 1),
        "image/jpeg" | _ => false,
    }
}

fn png_alpha(data: &[u8]) -> bool {
    data.len() >= 26 && data[25] == 4
        || data.len() >= 26 && data[25] == 6
        || data.windows(4).any(|chunk| chunk == *b"tRNS")
}

fn webp_alpha(data: &[u8]) -> bool {
    if data.len() < 21 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return false;
    }
    if &data[12..16] == b"VP8X" && data.len() > 20 && data[20] & 0x10 != 0 {
        return true;
    }
    if &data[12..16] == b"VP8L" && data.len() >= 25 && data[20] == 0x2f {
        let bits = u32::from_le_bytes(data[21..25].try_into().unwrap_or([0; 4]));
        return (bits >> 28) & 1 == 1;
    }
    false
}

fn validate_target(target: &ImageRequestTarget) -> Result<(), AttachmentError> {
    for (value, name) in [
        (target.width, "Image request width"),
        (target.height, "Image request height"),
        (target.max_image_bytes, "Image request maxImageBytes"),
        (target.image_target_bytes, "Image request imageTargetBytes"),
    ] {
        if value == 0 {
            return Err(AttachmentError::InvalidStorageId {
                id: format!("{name} must be a positive integer"),
            });
        }
    }
    if target.image_target_bytes > target.max_image_bytes {
        return Err(AttachmentError::InvalidStorageId {
            id: "Image request imageTargetBytes must not exceed maxImageBytes".to_owned(),
        });
    }
    Ok(())
}

fn validate_policy(policy: &ResizePolicy) -> Result<(), AttachmentError> {
    if !policy.min_shrink_factor.is_finite() || policy.min_shrink_factor <= 1.0 {
        return Err(AttachmentError::InvalidStorageId {
            id: "requestImageMinShrinkFactor must be a finite number greater than one".to_owned(),
        });
    }
    if !policy.byte_headroom.is_finite()
        || policy.byte_headroom <= 0.0
        || policy.byte_headroom > 1.0
    {
        return Err(AttachmentError::InvalidStorageId {
            id: "requestImageByteHeadroom must be a finite number in (0, 1]".to_owned(),
        });
    }
    Ok(())
}

/// Deterministic `sha256:` identity over the attachment, the target, and the encoder parameters.
#[must_use]
pub fn request_image_variant_id(
    attachment_id: &str,
    target: &ImageRequestTarget,
    policy: &ResizePolicy,
) -> String {
    let id = serde_json::to_string(attachment_id).unwrap_or_else(|_| "\"\"".to_owned());
    let shrink =
        serde_json::to_string(&policy.min_shrink_factor).unwrap_or_else(|_| "null".to_owned());
    let headroom =
        serde_json::to_string(&policy.byte_headroom).unwrap_or_else(|_| "null".to_owned());
    let descriptor = format!(
        "{{\"transformVersion\":\"{version}\",\"attachmentId\":{id},\"targetWidth\":{width},\"targetHeight\":{height},\"maxImageBytes\":{max},\"imageTargetBytes\":{target_bytes},\"resize\":{{\"minShrinkFactor\":{shrink},\"byteHeadroom\":{headroom}}},\"encoding\":{{\"webpQualities\":[85,75,60],\"webpEffort\":0,\"jpegQualities\":[85,75,60],\"order\":[\"alpha:webp\",\"opaque:jpeg\"],\"colourspace\":\"srgb\"}}}}",
        version = REQUEST_IMAGE_TRANSFORM_VERSION,
        width = target.width,
        height = target.height,
        max = target.max_image_bytes,
        target_bytes = target.image_target_bytes,
    );
    format!("sha256:{}", hex_sha256(descriptor.as_bytes()))
}

fn cache_path(root: &Path, hash: &str) -> PathBuf {
    let prefix = hash.get(..2).unwrap_or(hash);
    root.join("request-images").join(prefix).join(hash)
}

fn read_cached(path: &Path, target: &ImageRequestTarget, expected_alpha: bool) -> Option<Encoded> {
    let data = std::fs::read(path).ok()?;
    if u64::try_from(data.len()).unwrap_or(u64::MAX) > target.max_image_bytes {
        return None;
    }
    let media_type = super::detect_media_type(&data)?.to_owned();
    let (width, height) = super::image_dimensions(&media_type, &data)?;
    if width > target.width || height > target.height {
        return None;
    }
    let has_alpha = alpha_of(&data, &media_type);
    let compatible = !expected_alpha || has_alpha || media_type == "image/webp";
    if !compatible {
        return None;
    }
    Some(Encoded {
        data,
        media_type,
        width,
        height,
        has_alpha,
    })
}

fn write_cached(root: &Path, path: &Path, data: &[u8]) -> Result<(), AttachmentError> {
    let home = super::file::attachment_durable_home(root);
    super::file::ensure_durable_home(&home)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| AttachmentError::WriteFailed {
            reason: error.to_string(),
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        super::file::sync_directories(&super::file::created_directory_sync_chain(parent, &home))?;
    }
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let write = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| AttachmentError::WriteFailed {
                reason: error.to_string(),
            })?;
        file.write_all(data)
            .map_err(|error| AttachmentError::WriteFailed {
                reason: error.to_string(),
            })?;
        file.sync_all()
            .map_err(|error| AttachmentError::WriteFailed {
                reason: error.to_string(),
            })?;
        std::fs::rename(&temporary, path).map_err(|error| AttachmentError::WriteFailed {
            reason: error.to_string(),
        })?;
        if let Some(parent) = path.parent() {
            super::file::sync_directories(&super::file::published_entry_sync_chain(parent, root))?;
        }
        Ok(())
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    write
}

fn cancelled_error() -> AttachmentError {
    AttachmentError::ReadFailed {
        reason: "Attachment request cancelled.".to_owned(),
    }
}

fn hex_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn limiter() -> &'static Limiter {
    static LIMITER: OnceLock<Limiter> = OnceLock::new();
    LIMITER.get_or_init(|| Limiter::new(DEFAULT_IMAGE_COMPRESSION_CONCURRENCY))
}

fn flights() -> &'static Mutex<HashMap<String, Arc<Flight>>> {
    static FLIGHTS: OnceLock<Mutex<HashMap<String, Arc<Flight>>>> = OnceLock::new();
    FLIGHTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_flights() -> std::sync::MutexGuard<'static, HashMap<String, Arc<Flight>>> {
    flights()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One in-flight encode, shared the way upstream `SharedRequest` shares one promise.
///
/// The worker is the only caller of `produce`. Waiters block on its `Result` and do not encode
/// again. A waiter that cancels leaves; the shared encode aborts only when every waiter has left
/// and the result is not ready. An aborted flight is dropped so the next caller starts a new one.
fn share_inflight(
    key: String,
    cancelled: &dyn Fn() -> bool,
    produce: impl FnOnce(&dyn Fn() -> bool) -> Result<RequestImage, AttachmentError> + Send + 'static,
) -> Result<RequestImage, AttachmentError> {
    let flight = loop {
        if let Some(existing) = lock_flights().get(&key).map(Arc::clone) {
            if existing.abandoned() {
                let mut map = lock_flights();
                if map
                    .get(&key)
                    .is_some_and(|current| Arc::ptr_eq(current, &existing))
                {
                    map.remove(&key);
                }
                continue;
            }
            existing.join();
            return existing.wait(cancelled);
        }
        let created = Arc::new(Flight::new());
        created.join();
        let mut map = lock_flights();
        if map.contains_key(&key) {
            drop(map);
            created.release(false);
            continue;
        }
        map.insert(key.clone(), Arc::clone(&created));
        drop(map);
        break created;
    };

    let worker_flight = Arc::clone(&flight);
    let worker_key = key.clone();
    let generation = encode_generation();
    let started = std::thread::Builder::new()
        .name("girder-request-image".to_owned())
        .spawn(move || {
            set_encode_generation(generation);
            let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
                limiter().run(|| produce(&|| worker_flight.should_abort()))
            }));
            let result = match outcome {
                Ok(value) => value,
                Err(_) => Err(AttachmentError::ReadFailed {
                    reason: "Attachment request failed.".to_owned(),
                }),
            };
            worker_flight.settle(result);
            let mut map = lock_flights();
            if map
                .get(&worker_key)
                .is_some_and(|current| Arc::ptr_eq(current, &worker_flight))
            {
                map.remove(&worker_key);
            }
        });
    if started.is_err() {
        flight.settle(Err(AttachmentError::WriteFailed {
            reason: "could not start the image request".to_owned(),
        }));
        let mut map = lock_flights();
        if map
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, &flight))
        {
            map.remove(&key);
        }
    }
    flight.wait(cancelled)
}

struct Flight {
    inner: Mutex<FlightInner>,
    cv: Condvar,
}

struct FlightInner {
    waiters: usize,
    abort: bool,
    result: Option<Result<RequestImage, AttachmentError>>,
}

impl Flight {
    fn new() -> Self {
        Self {
            inner: Mutex::new(FlightInner {
                waiters: 0,
                abort: false,
                result: None,
            }),
            cv: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FlightInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn join(&self) {
        self.lock().waiters += 1;
    }

    /// The shared controller was aborted and has not settled. Upstream drops that flight.
    fn abandoned(&self) -> bool {
        let inner = self.lock();
        inner.abort && inner.result.is_none()
    }

    fn should_abort(&self) -> bool {
        self.lock().abort
    }

    fn settle(&self, result: Result<RequestImage, AttachmentError>) {
        let mut inner = self.lock();
        if inner.result.is_none() {
            inner.result = Some(result);
        }
        self.cv.notify_all();
    }

    fn release(&self, cancelled: bool) {
        let mut inner = self.lock();
        inner.waiters = inner.waiters.saturating_sub(1);
        if cancelled && inner.waiters == 0 && inner.result.is_none() {
            inner.abort = true;
            self.cv.notify_all();
        }
    }

    fn wait(&self, cancelled: &dyn Fn() -> bool) -> Result<RequestImage, AttachmentError> {
        loop {
            let inner = self.lock();
            if let Some(result) = inner.result.clone() {
                drop(inner);
                self.release(false);
                return result;
            }
            if cancelled() {
                drop(inner);
                self.release(true);
                return Err(cancelled_error());
            }
            let (guard, _) = self
                .cv
                .wait_timeout(inner, Duration::from_millis(25))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            drop(guard);
        }
    }
}

fn encode_generation() -> u64 {
    #[cfg(test)]
    {
        test_support::TEST_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
    }
    #[cfg(not(test))]
    {
        0
    }
}

fn set_encode_generation(generation: u64) {
    #[cfg(test)]
    test_support::ENCODE_GENERATION.set(generation);
    #[cfg(not(test))]
    let _ = generation;
}

fn enter_encode_for_tests() {
    #[cfg(test)]
    test_support::enter_encode();
}

struct Limiter {
    active: Mutex<usize>,
    cv: Condvar,
    max: usize,
}

impl Limiter {
    fn new(max: usize) -> Self {
        Self {
            active: Mutex::new(0),
            cv: Condvar::new(),
            max: max.clamp(1, MAX_IMAGE_COMPRESSION_CONCURRENCY),
        }
    }

    fn run<T>(&self, task: impl FnOnce() -> T) -> T {
        {
            let mut active = self
                .active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while *active >= self.max {
                active = self
                    .cv
                    .wait(active)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            *active += 1;
        }
        let _slot = LimiterGuard { limiter: self };
        task()
    }
}

struct LimiterGuard<'a> {
    limiter: &'a Limiter,
}

impl Drop for LimiterGuard<'_> {
    fn drop(&mut self) {
        let mut active = self
            .limiter
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *active = active.saturating_sub(1);
        self.limiter.cv.notify_one();
    }
}

#[cfg(test)]
mod test_support {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Condvar, Mutex, OnceLock};
    use std::time::Duration;

    pub(super) static TEST_GENERATION: AtomicU64 = AtomicU64::new(0);

    thread_local! {
        pub(super) static ENCODE_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    struct Gate {
        armed: bool,
        generation: u64,
        entered: usize,
        release: bool,
    }

    fn gate() -> &'static (Mutex<Gate>, Condvar) {
        static GATE: OnceLock<(Mutex<Gate>, Condvar)> = OnceLock::new();
        GATE.get_or_init(|| {
            (
                Mutex::new(Gate {
                    armed: false,
                    generation: 0,
                    entered: 0,
                    release: false,
                }),
                Condvar::new(),
            )
        })
    }

    pub(super) fn enter_encode() {
        let generation = ENCODE_GENERATION.get();
        if generation == 0 {
            return;
        }
        let (mutex, cv) = gate();
        let mut state = mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.armed || state.generation != generation {
            return;
        }
        state.entered += 1;
        while state.armed && state.generation == generation && !state.release {
            state = cv
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    pub(super) fn arm(generation: u64) {
        let (mutex, _) = gate();
        let mut state = mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.armed = true;
        state.generation = generation;
        state.entered = 0;
        state.release = false;
        TEST_GENERATION.store(generation, Ordering::SeqCst);
    }

    pub(super) fn entered() -> usize {
        let (mutex, _) = gate();
        mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entered
    }

    pub(super) fn release() {
        let (mutex, cv) = gate();
        let mut state = mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.release = true;
        state.armed = false;
        TEST_GENERATION.store(0, Ordering::SeqCst);
        cv.notify_all();
    }

    pub(super) fn wait_entered(minimum: usize) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if entered() >= minimum {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noisy_png(width: u32, height: u32) -> Vec<u8> {
        let mut image = image::RgbImage::new(width, height);
        for (index, pixel) in image.pixels_mut().enumerate() {
            let value = u8::try_from(index % 200).unwrap_or(1);
            *pixel = image::Rgb([value, value.wrapping_mul(3), value.wrapping_add(9)]);
        }
        let dynamic = image::DynamicImage::ImageRgb8(image);
        let mut bytes = Vec::new();
        dynamic
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("png");
        bytes
    }

    #[test]
    fn waiters_share_one_encode() {
        let generation = 41;
        test_support::arm(generation);
        let release = TestRelease;
        let root = std::env::temp_dir().join(format!(
            "girder-req-sf-{}-{}",
            std::process::id(),
            generation
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");
        let bytes = noisy_png(48, 32);
        let stored = DecodedImage {
            data: bytes,
            media_type: "image/png".to_owned(),
            name: None,
            width: Some(48),
            height: Some(32),
            original_width: None,
            original_height: None,
        };
        let target = ImageRequestTarget {
            width: 16,
            height: 16,
            max_image_bytes: 1024 * 1024,
            image_target_bytes: 1024 * 1024,
        };
        let policy = ResizePolicy::default();
        let mut results = Vec::new();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                read_request_image(&root, "sha256:one", &stored, &target, &policy, &|| false)
            });
            let second = scope.spawn(|| {
                read_request_image(&root, "sha256:one", &stored, &target, &policy, &|| false)
            });
            assert!(
                test_support::wait_entered(1),
                "the shared encode did not start"
            );
            std::thread::sleep(Duration::from_millis(80));
            assert_eq!(
                test_support::entered(),
                1,
                "a waiter encoded instead of sharing the in-flight result"
            );
            drop(release);
            results.push(first.join().expect("first"));
            results.push(second.join().expect("second"));
        });
        let first = results[0].as_ref().expect("encoded");
        let second = results[1].as_ref().expect("shared");
        assert_eq!(first.data, second.data);
        assert_eq!(first.variant_id, second.variant_id);
        let _ = std::fs::remove_dir_all(&root);
    }

    struct TestRelease;

    impl Drop for TestRelease {
        fn drop(&mut self) {
            test_support::release();
        }
    }
}
