//! Content-addressed image bytes under `attachments/v1`.
//!
//! The id is `sha256:` plus the hex digest of the admitted bytes. The same image stored twice is
//! one object: a later upload cannot change what an earlier reference means, because the path is
//! the digest and an existing object is left as it was written.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sha2::Digest;

use serde_json::json;

use super::{AttachmentError, DecodedImage, ImageRef, ImageShelf, detect_media_type};

/// A verbatim stored file reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredFileRef {
    /// Content-addressed storage identifier (`sha256:...`).
    pub id: String,
    /// Sanitized leaf display name.
    pub name: String,
    /// Exact byte length.
    pub bytes: u64,
}

/// Metadata for a stored prompt image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredImageMeta {
    /// Content-addressed storage identifier (`sha256:...`).
    pub id: String,
    /// Verified image media type.
    pub media_type: String,
    /// Exact encoded byte length.
    pub bytes: u64,
    /// Intrinsic width in pixels when determinable from the container header.
    pub width: Option<u64>,
    /// Intrinsic height in pixels when determinable from the container header.
    pub height: Option<u64>,
    /// Orientation-applied input width when normalization reduced the raster.
    pub original_width: Option<u64>,
    /// Orientation-applied input height when normalization reduced the raster.
    pub original_height: Option<u64>,
    /// Sanitized leaf display name, if any.
    pub name: Option<String>,
}

/// Extracts intrinsic `(width, height)` pixel dimensions from common raster formats.
#[must_use]
pub fn image_dimensions(media_type: &str, data: &[u8]) -> Option<(u64, u64)> {
    match media_type {
        "image/png" => png_dimensions(data),
        "image/gif" => gif_dimensions(data),
        "image/webp" => webp_dimensions(data),
        "image/jpeg" => jpeg_dimensions(data),
        _ => None,
    }
}

fn png_dimensions(data: &[u8]) -> Option<(u64, u64)> {
    if data.len() < 24 || &data[0..8] != b"\x89PNG\r\n\x1a\n" || &data[12..16] != b"IHDR" {
        return None;
    }
    let width = u64::from(u32::from_be_bytes(data[16..20].try_into().ok()?));
    let height = u64::from(u32::from_be_bytes(data[20..24].try_into().ok()?));
    (width > 0 && height > 0).then_some((width, height))
}

fn gif_dimensions(data: &[u8]) -> Option<(u64, u64)> {
    if data.len() < 10 || (&data[0..6] != b"GIF87a" && &data[0..6] != b"GIF89a") {
        return None;
    }
    let width = u64::from(u16::from_le_bytes(data[6..8].try_into().ok()?));
    let height = u64::from(u16::from_le_bytes(data[8..10].try_into().ok()?));
    (width > 0 && height > 0).then_some((width, height))
}

fn webp_dimensions(data: &[u8]) -> Option<(u64, u64)> {
    if data.len() < 30 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return None;
    }
    match &data[12..16] {
        b"VP8 " => {
            if data.len() < 30 || &data[23..26] != b"\x9d\x01\x2a" {
                return None;
            }
            let width = u64::from(u16::from_le_bytes(data[26..28].try_into().ok()?) & 0x3fff);
            let height = u64::from(u16::from_le_bytes(data[28..30].try_into().ok()?) & 0x3fff);
            (width > 0 && height > 0).then_some((width, height))
        }
        b"VP8L" => {
            if data.len() < 25 || data[20] != 0x2f {
                return None;
            }
            let bits = u32::from_le_bytes(data[21..25].try_into().ok()?);
            let width = u64::from(bits & 0x3fff) + 1;
            let height = u64::from((bits >> 14) & 0x3fff) + 1;
            Some((width, height))
        }
        b"VP8X" => {
            if data.len() < 30 {
                return None;
            }
            let width =
                (u64::from(data[24]) | (u64::from(data[25]) << 8) | (u64::from(data[26]) << 16))
                    + 1;
            let height =
                (u64::from(data[27]) | (u64::from(data[28]) << 8) | (u64::from(data[29]) << 16))
                    + 1;
            Some((width, height))
        }
        _ => None,
    }
}

fn jpeg_dimensions(data: &[u8]) -> Option<(u64, u64)> {
    if data.len() < 4 || data[0] != 0xff || data[1] != 0xd8 {
        return None;
    }
    let mut pos = 2usize;
    while pos + 1 < data.len() {
        while pos < data.len() && data[pos] != 0xff {
            pos += 1;
        }
        while pos < data.len() && data[pos] == 0xff {
            pos += 1;
        }
        if pos >= data.len() {
            break;
        }
        let marker = data[pos];
        pos += 1;
        if marker == 0x00 || marker == 0x01 || (0xd0..=0xd9).contains(&marker) {
            continue;
        }
        if pos + 2 > data.len() {
            break;
        }
        let segment_len = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
        if segment_len < 2 || pos + segment_len > data.len() {
            break;
        }
        let is_sof = matches!(
            marker,
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf
        );
        if is_sof && segment_len >= 7 {
            let height = u64::from(u16::from_be_bytes([data[pos + 3], data[pos + 4]]));
            let width = u64::from(u16::from_be_bytes([data[pos + 5], data[pos + 6]]));
            return (width > 0 && height > 0).then_some((width, height));
        }
        pos += segment_len;
    }
    None
}

/// A directory of immutable image objects.
#[derive(Clone, Debug)]
pub struct FileStore {
    root: PathBuf,
}

/// The directory `serve` and the live provider both read.
///
/// `GIRDER_HOME` when it is absolute, otherwise `~/.girder`, then `attachments/v1`. A relative
/// override cannot be resolved, so the store falls back to the system temporary directory rather
/// than a path that changes with the launch directory.
#[must_use]
pub fn environment_root() -> PathBuf {
    let home = std::env::var("HOME").ok();
    let override_home = std::env::var("GIRDER_HOME").ok();
    crate::util::home_paths::Paths::from_environment(home.as_deref(), override_home.as_deref())
        .map(|paths| paths.attachments())
        .unwrap_or_else(|_| {
            std::env::temp_dir()
                .join("girder")
                .join("attachments")
                .join("v1")
        })
}

impl FileStore {
    /// Opens the store at `root`.
    ///
    /// The directory is created on the first save. `root` has to be absolute: a relative root would
    /// follow whatever directory the process was started from.
    ///
    /// # Errors
    ///
    /// Returns [`AttachmentError::Store`] when `root` is relative or empty.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, AttachmentError> {
        let root = root.into();
        if root.as_os_str().is_empty() || !root.is_absolute() {
            return Err(AttachmentError::Store {
                reason: format!(
                    "the attachment directory must be absolute, got `{}`",
                    root.display()
                ),
            });
        }
        Ok(Self { root })
    }

    /// The directory objects are written under.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn object_path(&self, hex: &str) -> PathBuf {
        self.root.join("objects").join(&hex[..2]).join(hex)
    }

    fn meta_path(&self, hex: &str) -> PathBuf {
        self.root
            .join("objects")
            .join(&hex[..2])
            .join(format!("{hex}.meta"))
    }

    fn file_object_path(&self, hex: &str) -> PathBuf {
        self.root.join("file-objects").join(&hex[..2]).join(hex)
    }

    fn file_alias_dir(&self, hex: &str) -> PathBuf {
        self.root.join("files").join(&hex[..2]).join(hex)
    }

    /// Saves arbitrary verbatim bytes to the content-addressed store.
    ///
    /// The canonical object is `file-objects/<prefix>/<digest>`. A display hardlink is
    /// `files/<prefix>/<digest>/<safeName>` so a model-visible path ends in the filename.
    ///
    /// # Errors
    ///
    /// Returns [`AttachmentError::WriteFailed`] when the object cannot be published.
    pub fn save_file(
        &self,
        data: &[u8],
        name: Option<&str>,
    ) -> Result<StoredFileRef, AttachmentError> {
        self.save_file_chunks(std::iter::once(data), name, &|| false)
    }

    /// Streams one file from chunks, hashing as it writes.
    ///
    /// `cancelled` is polled between chunks. A cancellation before publication removes the staging
    /// file and does not leave a display name.
    ///
    /// # Errors
    ///
    /// Returns [`AttachmentError::ReadFailed`] when cancelled and [`AttachmentError::WriteFailed`]
    /// when the object cannot be published.
    pub fn save_file_chunks<C>(
        &self,
        chunks: impl IntoIterator<Item = C>,
        name: Option<&str>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StoredFileRef, AttachmentError>
    where
        C: AsRef<[u8]>,
    {
        let safe_name = file_leaf_name(name);
        let staged = self.stage_chunks(chunks, cancelled)?;
        let object = self.file_object_path(&staged.hex);
        self.publish_staged(&staged, &object)?;
        let alias = self.file_alias_dir(&staged.hex).join(&safe_name);
        self.link_alias(&object, &alias, &staged.hex)?;
        Ok(StoredFileRef {
            id: format!("sha256:{}", staged.hex),
            name: safe_name,
            bytes: staged.bytes,
        })
    }

    /// Reads one stored file in chunks and checks the digest and length at the end.
    ///
    /// # Errors
    ///
    /// Returns [`AttachmentError::NotFound`], [`AttachmentError::Corrupt`], or
    /// [`AttachmentError::ReadFailed`].
    pub fn read_file_chunks(
        &self,
        id: &str,
        expected_bytes: u64,
    ) -> Result<Vec<Vec<u8>>, AttachmentError> {
        self.read_file_chunks_with_cancel(id, expected_bytes, &|| false)
    }

    /// [`Self::read_file_chunks`] that stops between chunks when `cancelled` becomes true.
    ///
    /// # Errors
    ///
    /// Returns [`AttachmentError::ReadFailed`] when cancelled, plus the not-found, corrupt, and
    /// read errors of [`Self::read_file_chunks`].
    pub fn read_file_chunks_with_cancel(
        &self,
        id: &str,
        expected_bytes: u64,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<Vec<u8>>, AttachmentError> {
        if cancelled() {
            return Err(cancelled_attachment());
        }
        let hex = digest_hex(id)
            .ok_or_else(|| AttachmentError::InvalidStorageId { id: id.to_owned() })?;
        let path = self.file_host_path(id).ok_or(AttachmentError::NotFound)?;
        let file = std::fs::File::open(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                AttachmentError::NotFound
            } else {
                AttachmentError::ReadFailed {
                    reason: error.to_string(),
                }
            }
        })?;
        let mut reader = std::io::BufReader::new(file);
        let mut hasher = sha2::Sha256::new();
        let mut chunks = Vec::new();
        let mut total = 0u64;
        loop {
            let mut buf = vec![0u8; 1 << 16];
            let read = std::io::Read::read(&mut reader, &mut buf).map_err(|error| {
                AttachmentError::ReadFailed {
                    reason: error.to_string(),
                }
            })?;
            if read == 0 {
                break;
            }
            if cancelled() {
                return Err(cancelled_attachment());
            }
            buf.truncate(read);
            hasher.update(&buf);
            total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
            chunks.push(buf);
        }
        let digest = hasher.finalize();
        if hex_encode(&digest) != hex || total != expected_bytes {
            return Err(AttachmentError::Corrupt);
        }
        Ok(chunks)
    }

    /// Reads file reference metadata for a previously saved file object.
    #[must_use]
    pub fn fetch_file(&self, id: &str) -> Option<StoredFileRef> {
        let hex = digest_hex(id)?;
        let directory = self.file_alias_dir(hex);
        let mut names = std::fs::read_dir(&directory)
            .ok()?
            .flatten()
            .filter_map(|entry| {
                entry
                    .file_type()
                    .ok()
                    .filter(std::fs::FileType::is_file)
                    .map(|_| entry.file_name().to_string_lossy().into_owned())
            })
            .collect::<Vec<_>>();
        names.sort();
        let name = names.into_iter().next()?;
        let path = directory.join(&name);
        let bytes = std::fs::metadata(&path).ok()?.len();
        Some(StoredFileRef {
            id: id.to_owned(),
            name,
            bytes,
        })
    }

    /// Returns the content-addressed path of a stored image, when the object exists.
    #[must_use]
    pub fn image_host_path(&self, id: &str) -> Option<PathBuf> {
        let hex = digest_hex(id)?;
        let path = self.object_path(hex);
        path.is_file().then_some(path)
    }

    /// Returns the display path of a stored file, ending in its leaf name.
    #[must_use]
    pub fn file_host_path(&self, id: &str) -> Option<PathBuf> {
        let file = self.fetch_file(id)?;
        let hex = digest_hex(id)?;
        let path = self.file_alias_dir(hex).join(&file.name);
        path.is_file().then_some(path)
    }

    /// Reads stored image metadata (including dimensions when available) without reading image bytes
    /// unless dimensions were not cached yet.
    #[must_use]
    pub fn image_meta(&self, id: &str) -> Option<StoredImageMeta> {
        let hex = digest_hex(id)?;
        let object = self.object_path(hex);
        let metadata = std::fs::metadata(&object).ok()?;
        if !metadata.is_file() {
            return None;
        }
        let bytes = metadata.len();
        let meta = std::fs::read_to_string(self.meta_path(hex)).ok();
        let parsed = meta.and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
        let media_type = parsed
            .as_ref()
            .and_then(|value| value.get("mediaType"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("application/octet-stream")
            .to_owned();
        let name = parsed
            .as_ref()
            .and_then(|value| value.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let mut width = parsed
            .as_ref()
            .and_then(|value| value.get("width"))
            .and_then(serde_json::Value::as_u64);
        let mut height = parsed
            .as_ref()
            .and_then(|value| value.get("height"))
            .and_then(serde_json::Value::as_u64);
        if width.is_none() || height.is_none() {
            if let Ok(raw) = std::fs::read(&object) {
                if let Some((w, h)) = image_dimensions(&media_type, &raw) {
                    width = Some(w);
                    height = Some(h);
                }
            }
        }
        let original_width = parsed
            .as_ref()
            .and_then(|value| value.get("originalWidth"))
            .and_then(serde_json::Value::as_u64);
        let original_height = parsed
            .as_ref()
            .and_then(|value| value.get("originalHeight"))
            .and_then(serde_json::Value::as_u64);
        Some(StoredImageMeta {
            id: id.to_owned(),
            media_type,
            bytes,
            width,
            height,
            original_width,
            original_height,
            name,
        })
    }

    fn count(&self) -> usize {
        self.count_objects("objects") + self.count_objects("file-objects")
    }

    fn count_objects(&self, directory: &str) -> usize {
        let objects = self.root.join(directory);
        let Ok(shards) = std::fs::read_dir(&objects) else {
            return 0;
        };
        let mut total = 0;
        for shard in shards.flatten() {
            let Ok(entries) = std::fs::read_dir(shard.path()) else {
                continue;
            };
            total += entries
                .flatten()
                .filter(|entry| {
                    entry.path().extension().is_none_or(|extension| {
                        extension != "meta" && extension != "filemeta" && extension != "partial"
                    })
                })
                .count();
        }
        total
    }

    /// Publishes normalized images only after every member has been prepared.
    ///
    /// A failure removes objects this call newly linked. An object that already existed is left in
    /// place, because another reference may already name that digest.
    ///
    /// # Errors
    ///
    /// Returns [`AttachmentError::WriteFailed`] or [`AttachmentError::Corrupt`] from publication.
    pub fn save_prepared_images(
        &self,
        images: &[DecodedImage],
    ) -> Result<Vec<ImageRef>, AttachmentError> {
        self.save_prepared_images_with_cancel(images, &|| false)
    }

    /// [`Self::save_prepared_images`] that stops when `cancelled` becomes true.
    ///
    /// The check runs before each image is staged and between the chunks of that image. A
    /// cancellation removes the staging file and does not publish a reference.
    ///
    /// # Errors
    ///
    /// Returns [`AttachmentError::ReadFailed`] when cancelled, and the publication errors of
    /// [`Self::save_prepared_images`].
    pub fn save_prepared_images_with_cancel(
        &self,
        images: &[DecodedImage],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<ImageRef>, AttachmentError> {
        let mut staged: Vec<StagedObject> = Vec::with_capacity(images.len());
        for image in images {
            if cancelled() {
                for stage in &staged {
                    let _ = std::fs::remove_file(&stage.path);
                }
                return Err(cancelled_attachment());
            }
            match self.stage_chunks(std::iter::once(image.data.as_slice()), cancelled) {
                Ok(stage) => staged.push(stage),
                Err(error) => {
                    for stage in &staged {
                        let _ = std::fs::remove_file(&stage.path);
                    }
                    return Err(error);
                }
            }
        }
        let mut created = Vec::new();
        let publish = (|| {
            let mut refs = Vec::with_capacity(images.len());
            for (image, stage) in images.iter().zip(staged.iter()) {
                let object = self.object_path(&stage.hex);
                let newly = self.publish_staged(stage, &object)?;
                if newly {
                    created.push(object.clone());
                }
                self.write_image_meta(&stage.hex, image)?;
                refs.push(image_ref(&stage.hex, image));
            }
            Ok(refs)
        })();
        if publish.is_err() {
            for path in created {
                let _ = std::fs::remove_file(path);
            }
        }
        publish
    }

    /// Verifies digest, media type, byte length, and dimensions against `reference`.
    ///
    /// Name and original dimensions are returned as supplied. They are not read back from disk.
    ///
    /// # Errors
    ///
    /// [`AttachmentError::InvalidStorageId`] for a bad id, [`AttachmentError::NotFound`] when the
    /// object is absent, [`AttachmentError::Corrupt`] when the bytes disagree with the reference,
    /// and [`AttachmentError::NotAnImage`] when the header cannot be probed.
    pub fn read_image(&self, reference: &ImageRef) -> Result<DecodedImage, AttachmentError> {
        let hex = digest_hex(&reference.id).ok_or_else(|| AttachmentError::InvalidStorageId {
            id: reference.id.clone(),
        })?;
        let (Some(expected_width), Some(expected_height)) = (reference.width, reference.height)
        else {
            return Err(AttachmentError::InvalidStorageId {
                id: reference.id.clone(),
            });
        };
        let data = match std::fs::read(self.object_path(hex)) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(AttachmentError::NotFound);
            }
            Err(error) => {
                return Err(AttachmentError::ReadFailed {
                    reason: error.to_string(),
                });
            }
        };
        if hex_encode(&sha256(&data)) != hex
            || u64::try_from(data.len()).unwrap_or(u64::MAX) != reference.bytes
        {
            return Err(AttachmentError::Corrupt);
        }
        let Some(detected) = detect_media_type(&data) else {
            return Err(AttachmentError::NotAnImage);
        };
        let Some((width, height)) = image_dimensions(detected, &data) else {
            return Err(AttachmentError::NotAnImage);
        };
        if detected != reference.media_type || width != expected_width || height != expected_height
        {
            return Err(AttachmentError::Corrupt);
        }
        Ok(DecodedImage {
            data,
            media_type: detected.to_owned(),
            name: reference.name.clone(),
            width: Some(width),
            height: Some(height),
            original_width: reference.original_width,
            original_height: reference.original_height,
        })
    }

    /// Builds a model-request version of a stored image.
    ///
    /// Pixel geometry alone is not enough: the hard byte cap can shrink the raster further, and the
    /// result is cached under `request-images`.
    ///
    /// # Errors
    ///
    /// Returns the request-image errors from [`crate::attachment::request::read_request_image`].
    pub fn read_image_request(
        &self,
        attachment_id: &str,
        image: &DecodedImage,
        target: &super::request::ImageRequestTarget,
    ) -> Result<super::request::RequestImage, AttachmentError> {
        self.read_image_request_with_cancel(attachment_id, image, target, &|| false)
    }

    /// [`Self::read_image_request`] that aborts the shared encode when `cancelled` becomes true
    /// and this caller is the last waiter.
    ///
    /// # Errors
    ///
    /// Returns the request-image errors from [`crate::attachment::request::read_request_image`],
    /// including [`AttachmentError::ReadFailed`] when the request is cancelled.
    pub fn read_image_request_with_cancel(
        &self,
        attachment_id: &str,
        image: &DecodedImage,
        target: &super::request::ImageRequestTarget,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<super::request::RequestImage, AttachmentError> {
        super::request::read_request_image(
            &self.root,
            attachment_id,
            image,
            target,
            &super::request::ResizePolicy::default(),
            cancelled,
        )
    }
}

fn cancelled_attachment() -> AttachmentError {
    AttachmentError::ReadFailed {
        reason: "Attachment request cancelled.".to_owned(),
    }
}

impl ImageShelf for FileStore {
    fn insert(&self, _id: &str, image: DecodedImage) -> Result<ImageRef, AttachmentError> {
        let mut stored = image;
        stored.name = image_display_name(stored.name.as_deref());
        let saved = self.save_prepared_images(std::slice::from_ref(&stored))?;
        saved
            .into_iter()
            .next()
            .ok_or_else(|| AttachmentError::WriteFailed {
                reason: "prepared image batch was empty".to_owned(),
            })
    }

    fn fetch(&self, id: &str) -> Option<DecodedImage> {
        let hex = digest_hex(id)?;
        let bytes = std::fs::read(self.object_path(hex)).ok()?;
        if hex_encode(&sha256(&bytes)) != hex {
            return None;
        }
        let meta = std::fs::read_to_string(self.meta_path(hex)).ok();
        let parsed = meta.and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
        let media_type = parsed
            .as_ref()
            .and_then(|value| value.get("mediaType"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("application/octet-stream")
            .to_owned();
        let name = parsed
            .as_ref()
            .and_then(|value| value.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let width = parsed
            .as_ref()
            .and_then(|value| value.get("width"))
            .and_then(serde_json::Value::as_u64);
        let height = parsed
            .as_ref()
            .and_then(|value| value.get("height"))
            .and_then(serde_json::Value::as_u64);
        let original_width = parsed
            .as_ref()
            .and_then(|value| value.get("originalWidth"))
            .and_then(serde_json::Value::as_u64);
        let original_height = parsed
            .as_ref()
            .and_then(|value| value.get("originalHeight"))
            .and_then(serde_json::Value::as_u64);
        Some(DecodedImage {
            data: bytes,
            media_type,
            name,
            width,
            height,
            original_width,
            original_height,
        })
    }

    fn len(&self) -> usize {
        self.count()
    }

    fn capacity(&self) -> usize {
        usize::MAX
    }
}

impl FileStore {
    fn stage_chunks<C>(
        &self,
        chunks: impl IntoIterator<Item = C>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StagedObject, AttachmentError>
    where
        C: AsRef<[u8]>,
    {
        if cancelled() {
            return Err(AttachmentError::ReadFailed {
                reason: "Attachment request cancelled.".to_owned(),
            });
        }
        let staging = self.root.join("tmp");
        std::fs::create_dir_all(&staging).map_err(|error| AttachmentError::WriteFailed {
            reason: error.to_string(),
        })?;
        let home = attachment_durable_home(&self.root);
        ensure_durable_home(&home)?;
        sync_directories(&created_directory_sync_chain(&staging, &home))?;
        let temporary = staging.join(format!(
            "{}-{}",
            std::process::id(),
            NEXT_STAGE.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| AttachmentError::WriteFailed {
                reason: error.to_string(),
            })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
        }
        let mut hasher = sha2::Sha256::new();
        let mut bytes = 0u64;
        let write = (|| {
            for chunk in chunks {
                if cancelled() {
                    return Err(AttachmentError::ReadFailed {
                        reason: "Attachment request cancelled.".to_owned(),
                    });
                }
                let chunk = chunk.as_ref();
                std::io::Write::write_all(&mut file, chunk).map_err(|error| {
                    AttachmentError::WriteFailed {
                        reason: error.to_string(),
                    }
                })?;
                hasher.update(chunk);
                bytes = bytes.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
            }
            if cancelled() {
                return Err(AttachmentError::ReadFailed {
                    reason: "Attachment request cancelled.".to_owned(),
                });
            }
            file.sync_all()
                .map_err(|error| AttachmentError::WriteFailed {
                    reason: error.to_string(),
                })?;
            Ok(())
        })();
        if let Err(error) = write {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        Ok(StagedObject {
            path: temporary,
            hex: hex_encode(&hasher.finalize()),
            bytes,
        })
    }

    /// Links `staged` onto `target`. Returns whether this call created the object.
    #[allow(
        clippy::unused_self,
        reason = "publication is keyed by the staged path, not store state"
    )]
    fn publish_staged(
        &self,
        staged: &StagedObject,
        target: &Path,
    ) -> Result<bool, AttachmentError> {
        let parent = target
            .parent()
            .ok_or_else(|| AttachmentError::WriteFailed {
                reason: format!(
                    "attachment target `{}` has no parent directory",
                    target.display()
                ),
            })?;
        std::fs::create_dir_all(parent).map_err(|error| AttachmentError::WriteFailed {
            reason: error.to_string(),
        })?;
        let home = attachment_durable_home(&self.root);
        ensure_durable_home(&home)?;
        sync_directories(&created_directory_sync_chain(parent, &home))?;
        let created = match std::fs::hard_link(&staged.path, target) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let existing =
                    std::fs::read(target).map_err(|error| AttachmentError::ReadFailed {
                        reason: error.to_string(),
                    })?;
                if hex_encode(&sha256(&existing)) != staged.hex {
                    let _ = std::fs::remove_file(&staged.path);
                    return Err(AttachmentError::Corrupt);
                }
                false
            }
            Err(error) => {
                let _ = std::fs::remove_file(&staged.path);
                return Err(AttachmentError::WriteFailed {
                    reason: error.to_string(),
                });
            }
        };
        let _ = std::fs::remove_file(&staged.path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o400));
        }
        // The new directory entry lives in `parent`. Sync that directory and each ancestor up to,
        // but not including, the attachment root. `ensure_durable_home` already covered the root's
        // own parents through the filesystem root.
        sync_directories(&published_entry_sync_chain(parent, &self.root))?;
        Ok(created)
    }

    #[allow(
        clippy::unused_self,
        reason = "the alias link does not consult other store state"
    )]
    fn link_alias(&self, source: &Path, target: &Path, hex: &str) -> Result<(), AttachmentError> {
        let parent = target
            .parent()
            .ok_or_else(|| AttachmentError::WriteFailed {
                reason: format!(
                    "attachment alias `{}` has no parent directory",
                    target.display()
                ),
            })?;
        std::fs::create_dir_all(parent).map_err(|error| AttachmentError::WriteFailed {
            reason: error.to_string(),
        })?;
        let home = attachment_durable_home(&self.root);
        ensure_durable_home(&home)?;
        sync_directories(&created_directory_sync_chain(parent, &home))?;
        match std::fs::hard_link(source, target) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let existing =
                    std::fs::read(target).map_err(|error| AttachmentError::ReadFailed {
                        reason: error.to_string(),
                    })?;
                if hex_encode(&sha256(&existing)) != hex {
                    return Err(AttachmentError::Corrupt);
                }
            }
            Err(error) => {
                return Err(AttachmentError::WriteFailed {
                    reason: error.to_string(),
                });
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o400));
        }
        sync_directories(&published_entry_sync_chain(parent, &self.root))?;
        Ok(())
    }

    fn write_image_meta(&self, hex: &str, image: &DecodedImage) -> Result<(), AttachmentError> {
        let meta = self.meta_path(hex);
        if meta.is_file() {
            return Ok(());
        }
        let mut body = serde_json::Map::new();
        body.insert("mediaType".to_owned(), json!(image.media_type));
        body.insert("name".to_owned(), json!(image.name));
        if let Some(width) = image.width {
            body.insert("width".to_owned(), json!(width));
        }
        if let Some(height) = image.height {
            body.insert("height".to_owned(), json!(height));
        }
        if let Some(width) = image.original_width {
            body.insert("originalWidth".to_owned(), json!(width));
        }
        if let Some(height) = image.original_height {
            body.insert("originalHeight".to_owned(), json!(height));
        }
        crate::util::atomic_write::write_text_atomic(
            &meta,
            &serde_json::Value::Object(body).to_string(),
            crate::util::atomic_write::Mode::PRIVATE,
        )
        .map_err(|error| AttachmentError::WriteFailed {
            reason: error.to_string(),
        })?;
        if let Some(parent) = meta.parent() {
            sync_directories(&published_entry_sync_chain(parent, &self.root))?;
        }
        Ok(())
    }
}

/// How far a durability walk may climb. Upstream walks to the filesystem root; the cap stops a
/// cyclic or relative path from looping.
const DIRECTORY_SYNC_LIMIT: usize = 64;

/// `dirname(dirname(root))`, the home upstream vouches before publishing under `attachments/v1`.
pub(crate) fn attachment_durable_home(root: &Path) -> PathBuf {
    match root.parent().and_then(Path::parent) {
        Some(home) if !home.as_os_str().is_empty() => home.to_path_buf(),
        _ => filesystem_root(root),
    }
}

fn filesystem_root(path: &Path) -> PathBuf {
    let mut root = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Prefix(prefix) => root.push(prefix.as_os_str()),
            std::path::Component::RootDir => {
                root.push(component.as_os_str());
                return root;
            }
            _ => break,
        }
    }
    if root.as_os_str().is_empty() {
        PathBuf::from(std::path::Component::RootDir.as_os_str())
    } else {
        root
    }
}

fn parent_directory(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    if parent.as_os_str().is_empty() || parent == path {
        None
    } else {
        Some(parent.to_path_buf())
    }
}

/// Directories synced after `directory` is created.
///
/// Starts at the parent of `directory` and continues through `boundary` inclusive. That is
/// upstream `ensureDurableDirectory`: the new directory's own entries are synced later, when a
/// child is published.
pub(crate) fn created_directory_sync_chain(directory: &Path, boundary: &Path) -> Vec<PathBuf> {
    let boundary = boundary.to_path_buf();
    let mut level = directory.to_path_buf();
    let mut chain = Vec::new();
    for _ in 0..DIRECTORY_SYNC_LIMIT {
        if level == boundary {
            break;
        }
        let Some(parent) = parent_directory(&level) else {
            break;
        };
        chain.push(parent.clone());
        if parent == level {
            break;
        }
        level = parent;
    }
    chain
}

/// Directories synced after a file name is linked into `directory`.
///
/// Includes `directory` and stops before `root`. That is upstream's post-link walk.
pub(crate) fn published_entry_sync_chain(directory: &Path, root: &Path) -> Vec<PathBuf> {
    let root = root.to_path_buf();
    let mut level = directory.to_path_buf();
    let mut chain = Vec::new();
    for _ in 0..DIRECTORY_SYNC_LIMIT {
        if level == root {
            break;
        }
        chain.push(level.clone());
        let Some(parent) = parent_directory(&level) else {
            break;
        };
        if parent == level {
            break;
        }
        level = parent;
    }
    chain
}

fn durable_homes() -> &'static Mutex<std::collections::HashSet<PathBuf>> {
    static HOMES: std::sync::OnceLock<Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::OnceLock::new();
    HOMES.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// Proves `home` and every ancestor down to the filesystem root once per process.
///
/// Upstream does this because a directory another process created is not yet durable. Re-syncing
/// is harmless; skipping it can drop a directory the session log already names.
pub(crate) fn ensure_durable_home(home: &Path) -> Result<(), AttachmentError> {
    let key = home.to_path_buf();
    {
        let guard = durable_homes()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.contains(&key) {
            return Ok(());
        }
    }
    sync_directories(&created_directory_sync_chain(home, &filesystem_root(home)))?;
    durable_homes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key);
    Ok(())
}

pub(crate) fn sync_directories(paths: &[PathBuf]) -> Result<(), AttachmentError> {
    for path in paths {
        sync_directory(path)?;
    }
    Ok(())
}

fn sync_directory(path: &Path) -> Result<(), AttachmentError> {
    #[cfg(unix)]
    {
        let file = std::fs::File::open(path).map_err(|error| AttachmentError::WriteFailed {
            reason: error.to_string(),
        })?;
        file.sync_all()
            .map_err(|error| AttachmentError::WriteFailed {
                reason: error.to_string(),
            })?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

static NEXT_STAGE: AtomicU64 = AtomicU64::new(1);

fn digest_hex(id: &str) -> Option<&str> {
    let hex = id.strip_prefix("sha256:")?;
    if hex.len() == 64
        && hex
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        Some(hex)
    } else {
        None
    }
}

/// Display name stored on an image reference. Paths are reduced to a leaf; `.` and `..` are kept.
#[must_use]
pub fn image_display_name(value: Option<&str>) -> Option<String> {
    let value = value?;
    let split = value.rfind(['/', '\\']).map_or(0, |index| index + 1);
    let leaf: String = value[split..]
        .chars()
        .filter(|char| !matches!(*char, '\u{0000}'..='\u{001f}' | '\u{007f}'))
        .collect();
    let leaf = utf16_prefix(leaf.trim(), 255);
    if leaf.is_empty() { None } else { Some(leaf) }
}

/// Sanitized leaf name for a verbatim file. Matches upstream `fileLeafName`.
#[must_use]
pub fn file_leaf_name(value: Option<&str>) -> String {
    let Some(value) = value else {
        return "file".to_owned();
    };
    let split = value.rfind(['/', '\\']).map_or(0, |index| index + 1);
    let leaf: String = value[split..]
        .chars()
        .filter(|char| !matches!(*char, '\u{0000}'..='\u{001f}' | '\u{007f}'))
        .map(|char| match char {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            other => other,
        })
        .collect();
    let mut clean = leaf.trim().trim_end_matches(['.', ' ']).to_owned();
    if is_windows_device_name(&clean) {
        clean.insert(0, '_');
    }
    utf8_prefix(&clean, 255)
        .trim_end_matches(['.', ' '])
        .clone_into(&mut clean);
    if clean.is_empty() || clean == "." || clean == ".." {
        "file".to_owned()
    } else {
        clean
    }
}

fn utf16_prefix(value: &str, max_units: usize) -> String {
    let mut units = 0usize;
    let mut end = 0usize;
    for (index, character) in value.char_indices() {
        let need = character.len_utf16();
        if units + need > max_units {
            break;
        }
        units += need;
        end = index + character.len_utf8();
    }
    value[..end].to_owned()
}

fn utf8_prefix(value: &str, max_bytes: usize) -> String {
    let mut bytes = 0usize;
    let mut end = 0usize;
    for (index, character) in value.char_indices() {
        let need = character.len_utf8();
        if bytes + need > max_bytes {
            break;
        }
        bytes += need;
        end = index + need;
    }
    value[..end].to_owned()
}

fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let stem = stem.trim_end_matches(['.', ' ']);
    let lower = stem.to_ascii_lowercase();
    matches!(lower.as_str(), "con" | "prn" | "aux" | "nul")
        || ((lower.starts_with("com") || lower.starts_with("lpt"))
            && lower.len() == 4
            && lower.as_bytes()[3].is_ascii_digit()
            && lower.as_bytes()[3] != b'0')
}

struct StagedObject {
    path: PathBuf,
    hex: String,
    bytes: u64,
}

fn image_ref(hex: &str, image: &DecodedImage) -> ImageRef {
    ImageRef {
        id: format!("sha256:{hex}"),
        media_type: image.media_type.clone(),
        bytes: u64::try_from(image.data.len()).unwrap_or(u64::MAX),
        name: image.name.clone(),
        width: image
            .width
            .or_else(|| image_dimensions(&image.media_type, &image.data).map(|(w, _)| w)),
        height: image
            .height
            .or_else(|| image_dimensions(&image.media_type, &image.data).map(|(_, h)| h)),
        original_width: image.original_width,
        original_height: image.original_height,
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// SHA-256 of `message`, FIPS 180-4.
fn sha256(message: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (message.len() as u64).saturating_mul(8);
    let mut padded = message.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.chunks(64) {
        let mut words = [0u32; 64];
        for index in 0..16 {
            let start = index * 4;
            words[index] = u32::from_be_bytes(chunk[start..start + 4].try_into().expect("4 bytes"));
        }
        for index in 16..64 {
            let small = words[index - 15].rotate_right(7)
                ^ words[index - 15].rotate_right(18)
                ^ (words[index - 15] >> 3);
            let large = words[index - 2].rotate_right(17)
                ^ words[index - 2].rotate_right(19)
                ^ (words[index - 2] >> 10);
            words[index] = words[index - 16]
                .wrapping_add(small)
                .wrapping_add(words[index - 7])
                .wrapping_add(large);
        }
        let mut a = state[0];
        let mut b = state[1];
        let mut c = state[2];
        let mut d = state[3];
        let mut e = state[4];
        let mut f = state[5];
        let mut g = state[6];
        let mut h = state[7];
        for index in 0..64 {
            let sigma1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choose = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(sigma1)
                .wrapping_add(choose)
                .wrapping_add(K[index])
                .wrapping_add(words[index]);
            let sigma0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = sigma0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
    let mut out = [0u8; 32];
    for (index, word) in state.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("girder-attach-{}-{sequence}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    #[test]
    fn sync_chain_visits_parents_up_to_the_attachment_root() {
        let root = Path::new("/var/girder/attachments/v1");
        let home = Path::new("/var/girder");
        let parent = root.join("objects").join("ab");
        assert_eq!(attachment_durable_home(root), home);
        assert_eq!(
            published_entry_sync_chain(&parent, root),
            vec![parent.clone(), root.join("objects")]
        );
        assert_eq!(
            created_directory_sync_chain(&parent, home),
            vec![
                root.join("objects"),
                root.to_path_buf(),
                PathBuf::from("/var/girder/attachments"),
                PathBuf::from("/var/girder"),
            ]
        );
        assert_eq!(
            created_directory_sync_chain(home, Path::new("/")),
            vec![PathBuf::from("/var"), PathBuf::from("/")]
        );
        assert!(published_entry_sync_chain(root, root).is_empty());
    }

    #[test]
    fn syncing_a_created_attachment_directory_does_not_panic() {
        let root = scratch().join("attachments").join("v1");
        let parent = root.join("objects").join("ab");
        std::fs::create_dir_all(&parent).expect("mkdir");
        let home = attachment_durable_home(&root);
        ensure_durable_home(&home).expect("home");
        sync_directories(&created_directory_sync_chain(&parent, &home)).expect("created");
        sync_directories(&published_entry_sync_chain(&parent, &root)).expect("published");
        let _ = std::fs::remove_dir_all(scratch_root_of(&root));
    }

    fn scratch_root_of(root: &Path) -> PathBuf {
        // scratch()/attachments/v1 -> scratch()
        root.parent()
            .and_then(Path::parent)
            .unwrap_or(root)
            .to_path_buf()
    }

    #[test]
    fn sha256_matches_the_empty_and_abc_vectors() {
        assert_eq!(
            hex_encode(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_encode(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn the_same_bytes_share_one_object_and_a_new_store_reads_it() {
        let root = scratch();
        let store = FileStore::open(&root).expect("open");
        let image = DecodedImage {
            data: b"png-bytes".to_vec(),
            media_type: "image/png".to_owned(),
            name: Some(r"C:\shots\diagram.png".to_owned()),
            width: None,
            height: None,
            original_width: None,
            original_height: None,
        };
        let first = store.insert("ignored", image.clone()).expect("save");
        let second = store.insert("other", image).expect("save again");
        assert_eq!(first.id, second.id);
        assert!(first.id.starts_with("sha256:"));
        assert_eq!(first.name.as_deref(), Some("diagram.png"));
        assert_eq!(store.len(), 1);

        let reopened = FileStore::open(&root).expect("reopen");
        let loaded = reopened.fetch(&first.id).expect("loaded");
        assert_eq!(loaded.data, b"png-bytes");
        assert_eq!(loaded.media_type, "image/png");
        assert_eq!(loaded.name.as_deref(), Some("diagram.png"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_tampered_object_is_not_returned() {
        let root = scratch();
        let store = FileStore::open(&root).expect("open");
        let saved = store
            .insert(
                "ignored",
                DecodedImage {
                    data: b"intact".to_vec(),
                    media_type: "image/png".to_owned(),
                    name: None,
                    width: None,
                    height: None,
                    original_width: None,
                    original_height: None,
                },
            )
            .expect("save");
        let hex = saved.id.strip_prefix("sha256:").expect("prefix");
        let object = store.object_path(hex);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o600))
                .expect("writable");
        }
        std::fs::write(&object, b"changed").expect("tamper");
        assert!(store.fetch(&saved.id).is_none());
        assert!(store.fetch("../secrets").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_relative_root_is_refused() {
        let error = FileStore::open("attachments").expect_err("relative");
        assert!(matches!(error, AttachmentError::Store { .. }));
    }

    #[test]
    fn saves_and_reads_verbatim_files_and_dimensions() {
        let root = scratch();
        let store = FileStore::open(&root).expect("open");
        let file = store
            .save_file(b"hello world", Some(r"C:\tmp\notes & refs.txt"))
            .expect("save file");
        assert!(file.id.starts_with("sha256:"));
        assert_eq!(file.name, "notes & refs.txt");
        assert_eq!(file.bytes, 11);
        assert_eq!(store.fetch_file(&file.id), Some(file.clone()));
        assert!(store.file_host_path(&file.id).is_some());
        assert_eq!(store.len(), 1);

        let png = [
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x2a, 0x00, 0x00, 0x00, 0x18,
        ];
        assert_eq!(image_dimensions("image/png", &png), Some((42, 24)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn staged_receipts_bind_rollback_and_retire() {
        let staged = Arc::new(StagedUploadRegistry::new());
        let r1 = staged.stage_file(
            "s1",
            StoredFileRef {
                id: "sha256:aaa".to_owned(),
                name: "doc.txt".to_owned(),
                bytes: 5,
            },
        );
        assert!(staged.resolve("s1", &r1).is_some());
        assert!(staged.resolve("s2", &r1).is_none());

        {
            let _guard = staged
                .bind_prompt("s1", std::slice::from_ref(&r1), "req-1")
                .expect("bound");
        }
        // Uncommitted guard rolls back on drop; receipt stays bound to nothing and can bind again.
        let guard = staged
            .bind_prompt("s1", std::slice::from_ref(&r1), "req-2")
            .expect("rebound");
        guard.commit();
        staged.retire_prompt("s1", "req-2");
        assert!(staged.resolve("s1", &r1).is_none());
    }

    #[test]
    fn default_limits_match_upstream() {
        assert_eq!(super::super::DEFAULT_MAX_IMAGE_BYTES, 50 * 1024 * 1024);
        assert_eq!(super::super::DEFAULT_MAX_BATCH_BYTES, 200 * 1024 * 1024);
        assert_eq!(super::super::DEFAULT_MAX_IMAGES_PER_BATCH, 20);
        let limits = super::super::Limits::default();
        assert_eq!(limits.max_image_bytes, 50 * 1024 * 1024);
        assert_eq!(limits.max_batch_bytes, 200 * 1024 * 1024);
    }

    #[test]
    fn file_leaf_name_matches_upstream_cases() {
        assert_eq!(file_leaf_name(Some("notes.pdf")), "notes.pdf");
        assert_eq!(file_leaf_name(Some("/home/user/data.csv")), "data.csv");
        assert_eq!(
            file_leaf_name(Some(r"C:\Users\me\report.docx")),
            "report.docx"
        );
        assert_eq!(file_leaf_name(Some("a\u{0000}b\u{001f}.txt")), "ab.txt");
        assert_eq!(
            file_leaf_name(Some("a<b>c:d\"e|f?g*h.txt")),
            "a_b_c_d_e_f_g_h.txt"
        );
        assert_eq!(
            file_leaf_name(Some(&format!("{}.bin", "x".repeat(300)))).len(),
            255
        );
        assert_eq!(file_leaf_name(Some("report. ")), "report");
        assert_eq!(file_leaf_name(Some("CON")), "_CON");
        assert_eq!(file_leaf_name(Some("com1.txt")), "_com1.txt");
        assert_eq!(file_leaf_name(Some("con .txt")), "_con .txt");
        assert_eq!(file_leaf_name(Some("com10.txt")), "com10.txt");
        assert_eq!(file_leaf_name(None), "file");
        assert_eq!(file_leaf_name(Some("")), "file");
        assert_eq!(file_leaf_name(Some(".")), "file");
        assert_eq!(file_leaf_name(Some("..")), "file");
        let multibyte = file_leaf_name(Some(&format!("{}.txt", "文".repeat(100))));
        assert!(multibyte.len() <= 255);
        assert!(multibyte.is_char_boundary(multibyte.len()));
    }

    #[test]
    fn verbatim_files_use_object_and_display_hardlink() {
        let root = scratch();
        let store = FileStore::open(&root).expect("open");
        let saved = store.save_file(&[7, 7, 7], Some("blob.bin")).expect("save");
        let hex = saved.id.strip_prefix("sha256:").expect("digest");
        let display = store.file_host_path(&saved.id).expect("display path");
        assert!(display.ends_with(format!("{hex}/blob.bin")));
        let object = store.file_object_path(hex);
        assert!(object.is_file(), "{}", object.display());
        assert_eq!(std::fs::read(&display).expect("read alias"), [7, 7, 7]);
        assert_eq!(std::fs::read(&object).expect("read object"), [7, 7, 7]);
        let chunks = store.read_file_chunks(&saved.id, 3).expect("chunks");
        assert_eq!(chunks.concat(), [7, 7, 7]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_image_base64_uses_the_upstream_code() {
        let error = super::super::admit_image(
            &super::super::EncodedImage {
                data: String::new(),
                media_type: "image/png".to_owned(),
                name: None,
            },
            &super::super::Limits::default(),
        )
        .expect_err("empty");
        assert_eq!(error.code(), "INVALID_IMAGE_BASE64");
    }

    #[test]
    fn a_later_invalid_image_publishes_nothing() {
        let root = scratch();
        let store = FileStore::open(&root).expect("open");
        let png = {
            let image = image::DynamicImage::new_rgb8(4, 4);
            let mut bytes = Vec::new();
            image
                .write_to(
                    &mut std::io::Cursor::new(&mut bytes),
                    image::ImageFormat::Png,
                )
                .expect("png");
            bytes
        };
        let images = [
            super::super::EncodedImage {
                data: super::super::encode_base64(&png),
                media_type: "image/png".to_owned(),
                name: Some("ok.png".to_owned()),
            },
            super::super::EncodedImage {
                data: super::super::encode_base64(b"not-an-image"),
                media_type: "image/png".to_owned(),
                name: None,
            },
        ];
        let error = super::super::prepare_encoded_images(
            &images,
            &super::super::Limits::default(),
            &super::super::normalize::NormalizationPolicy::default(),
        )
        .expect_err("second image");
        assert_eq!(error.code(), "INVALID_IMAGE");
        assert_eq!(store.len(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn inline_prepare_normalizes_before_publish() {
        let mut bytes = {
            let image = image::DynamicImage::new_rgba8(6, 6);
            let mut bytes = Vec::new();
            image
                .write_to(
                    &mut std::io::Cursor::new(&mut bytes),
                    image::ImageFormat::Png,
                )
                .expect("png");
            bytes
        };
        let text = b"Comment\0x";
        let mut typed = b"tEXt".to_vec();
        typed.extend_from_slice(text);
        let mut chunk = Vec::new();
        chunk.extend_from_slice(&u32::try_from(text.len()).unwrap_or(0).to_be_bytes());
        chunk.extend_from_slice(&typed);
        chunk.extend_from_slice(&png_crc(&typed).to_be_bytes());
        let end = bytes.len() - 12;
        bytes.splice(end..end, chunk);
        let prepared = super::super::prepare_encoded_images(
            &[super::super::EncodedImage {
                data: super::super::encode_base64(&bytes),
                media_type: "image/png".to_owned(),
                name: Some(r"C:\shots\diagram.png".to_owned()),
            }],
            &super::super::Limits::default(),
            &super::super::normalize::NormalizationPolicy {
                max_bytes: 1,
                ..super::super::normalize::NormalizationPolicy::default()
            },
        )
        .expect("prepared");
        assert_eq!(prepared[0].media_type, "image/webp");
        assert_eq!(prepared[0].name.as_deref(), Some("diagram.png"));
        assert_eq!((prepared[0].width, prepared[0].height), (Some(6), Some(6)));
    }

    #[test]
    fn read_image_distinguishes_missing_corrupt_and_bad_refs() {
        let root = scratch();
        let store = FileStore::open(&root).expect("open");
        let image = image::DynamicImage::new_rgb8(5, 3);
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("png");
        let prepared = super::super::prepare_encoded_images(
            &[super::super::EncodedImage {
                data: super::super::encode_base64(&bytes),
                media_type: "image/png".to_owned(),
                name: None,
            }],
            &super::super::Limits::default(),
            &super::super::normalize::NormalizationPolicy::default(),
        )
        .expect("prepare");
        let saved = store.save_prepared_images(&prepared).expect("save");
        let reference = &saved[0];
        let loaded = store.read_image(reference).expect("read");
        assert_eq!(
            loaded.data.len(),
            usize::try_from(reference.bytes).unwrap_or(0)
        );
        assert_eq!(loaded.data, prepared[0].data);
        let mut wrong = reference.clone();
        wrong.width = Some(reference.width.unwrap_or(1) + 1);
        assert!(matches!(
            store.read_image(&wrong),
            Err(AttachmentError::Corrupt)
        ));
        let missing = ImageRef {
            id: "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .to_owned(),
            ..reference.clone()
        };
        assert!(matches!(
            store.read_image(&missing),
            Err(AttachmentError::NotFound)
        ));
        let bad = ImageRef {
            id: "../escape".to_owned(),
            ..reference.clone()
        };
        assert_eq!(
            store.read_image(&bad).expect_err("bad").code(),
            "INVALID_ATTACHMENT_REF"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn request_image_too_large_and_cache_round_trip() {
        let root = scratch();
        let store = FileStore::open(&root).expect("open");
        let mut image = image::RgbImage::new(16, 12);
        for (index, pixel) in image.pixels_mut().enumerate() {
            let value = u8::try_from(index % 200).unwrap_or(1);
            *pixel = image::Rgb([value, value.wrapping_mul(5), 30]);
        }
        let dynamic = image::DynamicImage::ImageRgb8(image);
        let mut bytes = Vec::new();
        dynamic
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("png");
        let prepared = super::super::prepare_encoded_images(
            &[super::super::EncodedImage {
                data: super::super::encode_base64(&bytes),
                media_type: "image/png".to_owned(),
                name: None,
            }],
            &super::super::Limits::default(),
            &super::super::normalize::NormalizationPolicy::default(),
        )
        .expect("prepare");
        let saved = store.save_prepared_images(&prepared).expect("save");
        let stored = store.fetch(&saved[0].id).expect("fetch");
        let tiny = super::super::request::ImageRequestTarget {
            width: 16,
            height: 12,
            max_image_bytes: 20,
            image_target_bytes: 20,
        };
        let error = store
            .read_image_request(&saved[0].id, &stored, &tiny)
            .expect_err("too large");
        assert_eq!(error.code(), "IMAGE_REQUEST_TOO_LARGE");

        let cached_target = super::super::request::ImageRequestTarget {
            width: 8,
            height: 8,
            max_image_bytes: 1024 * 1024,
            image_target_bytes: 1024 * 1024,
        };
        let first = store
            .read_image_request(&saved[0].id, &stored, &cached_target)
            .expect("request");
        let second = store
            .read_image_request(&saved[0].id, &stored, &cached_target)
            .expect("cached");
        assert_eq!(first.data, second.data);
        assert_eq!(first.variant_id, second.variant_id);
        assert!(first.width <= 8 && first.height <= 8);
        let hash = first.variant_id.strip_prefix("sha256:").expect("variant");
        let cache = root.join("request-images").join(&hash[..2]).join(hash);
        assert!(cache.is_file(), "cache {}", cache.display());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn png_crc(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for byte in data {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        crc ^ 0xffff_ffff
    }
}

/// One staged upload attachment bound to a session until admitted or retired.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StagedAttachment {
    /// A verbatim stored file.
    File(StoredFileRef),
    /// A stored prompt image with the byte length of the uploaded payload.
    Image {
        /// Stored image metadata.
        attachment: StoredImageMeta,
        /// Encoded upload byte count counted toward `max_message_image_bytes`.
        encoded_bytes: u64,
    },
}

#[derive(Clone, Debug)]
struct StagedEntry {
    attachment: StagedAttachment,
    request_id: Option<String>,
}

/// Session-scoped staged upload receipt registry.
///
/// Mirrors upstream `FileUploads`'s staged map: receipts belong strictly to one session, bind
/// atomically with rollback if admission fails, and retire when the prompt lands in the log or is
/// removed from the pending queue.
#[derive(Debug, Default)]
pub struct StagedUploadRegistry {
    sessions: Mutex<BTreeMap<String, BTreeMap<String, StagedEntry>>>,
    next_id: AtomicU64,
}

impl StagedUploadRegistry {
    /// Creates an empty staged-upload registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn allocate_receipt_id(&self) -> String {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        format!("rcpt-{nanos:x}-{seq:x}")
    }

    /// Stages a verbatim file upload for `session_id` and returns its opaque receipt id.
    pub fn stage_file(&self, session_id: &str, file: StoredFileRef) -> String {
        self.stage(session_id, StagedAttachment::File(file))
    }

    /// Stages an image upload for `session_id` and returns its opaque receipt id.
    pub fn stage_image(
        &self,
        session_id: &str,
        image: StoredImageMeta,
        encoded_bytes: u64,
    ) -> String {
        self.stage(
            session_id,
            StagedAttachment::Image {
                attachment: image,
                encoded_bytes,
            },
        )
    }

    fn stage(&self, session_id: &str, attachment: StagedAttachment) -> String {
        let receipt_id = self.allocate_receipt_id();
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions.entry(session_id.to_owned()).or_default().insert(
            receipt_id.clone(),
            StagedEntry {
                attachment,
                request_id: None,
            },
        );
        receipt_id
    }

    /// Resolves one staged receipt for `session_id`.
    #[must_use]
    pub fn resolve(&self, session_id: &str, receipt_id: &str) -> Option<StagedAttachment> {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions
            .get(session_id)?
            .get(receipt_id)
            .map(|entry| entry.attachment.clone())
    }

    /// Binds `receipt_ids` to `request_id` while admitting a prompt.
    ///
    /// Dropping the returned guard restores previous bindings unless [`PromptReceiptGuard::commit`]
    /// is called.
    ///
    /// # Errors
    ///
    /// Returns `Err(())` if any receipt id is unknown or belongs to a different session.
    pub fn bind_prompt(
        self: &Arc<Self>,
        session_id: &str,
        receipt_ids: &[String],
        request_id: &str,
    ) -> Result<PromptReceiptGuard, ()> {
        if receipt_ids.is_empty() {
            return Ok(PromptReceiptGuard {
                registry: Arc::clone(self),
                session_id: session_id.to_owned(),
                previous: Vec::new(),
                committed: true,
            });
        }
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(staged) = sessions.get_mut(session_id) else {
            return Err(());
        };
        let mut previous = Vec::with_capacity(receipt_ids.len());
        for receipt_id in receipt_ids {
            let Some(entry) = staged.get(receipt_id) else {
                return Err(());
            };
            previous.push((receipt_id.clone(), entry.request_id.clone()));
        }
        for receipt_id in receipt_ids {
            if let Some(entry) = staged.get_mut(receipt_id) {
                entry.request_id = Some(request_id.to_owned());
            }
        }
        Ok(PromptReceiptGuard {
            registry: Arc::clone(self),
            session_id: session_id.to_owned(),
            previous,
            committed: false,
        })
    }

    /// Retires every staged receipt accepted under `request_id` for `session_id`.
    pub fn retire_prompt(&self, session_id: &str, request_id: &str) {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(staged) = sessions.get_mut(session_id) else {
            return;
        };
        staged.retain(|_, entry| entry.request_id.as_deref() != Some(request_id));
        if staged.is_empty() {
            sessions.remove(session_id);
        }
    }

    /// Drops all staged receipts owned by `session_id`.
    pub fn clear_session(&self, session_id: &str) {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions.remove(session_id);
    }
}

/// Guard restoring staged receipt bindings unless [`Self::commit`] is called.
pub struct PromptReceiptGuard {
    registry: Arc<StagedUploadRegistry>,
    session_id: String,
    previous: Vec<(String, Option<String>)>,
    committed: bool,
}

impl PromptReceiptGuard {
    /// Keeps the new `request_id` bindings until `retire_prompt` runs.
    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for PromptReceiptGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut sessions = self
            .registry
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(staged) = sessions.get_mut(&self.session_id) else {
            return;
        };
        for (receipt_id, prev) in &self.previous {
            if let Some(entry) = staged.get_mut(receipt_id) {
                entry.request_id = prev.clone();
            }
        }
    }
}
