//! Provider-independent image normalization aligned with DSH `attachment-local`.
//!
//! A source passes through only when it is already a single-frame 8-bit sRGB image with no
//! descriptive metadata and inside every normalization budget. Everything else is oriented,
//! stripped, and re-encoded: transparent rasters become WebP and opaque rasters become JPEG,
//! through the quality ladder 85 / 75 / 60. When every quality exceeds the byte target the
//! smallest ladder result is kept; the edges are not halved again.
//!
//! Lossy WebP uses the system `libwebp` 1.3 encoder. Sharp's `webp({ quality, effort: 0 })` is
//! `WebPConfigPreset(DEFAULT, quality)` with `method = 0`, `alpha_quality = 100`, and
//! `use_sharp_yuv = 0`. Those are the knobs this encoder sets. The bytes still will not match
//! Sharp: Lanczos and colour management differ, and libwebp's exact bitstream also depends on the
//! library build. The ladder, the codec choice, and the "keep the smallest, do not shrink further"
//! rule do match. The `image` crate's WebP encoder is lossless-only, which cannot express the ladder.
//!
//! JPEG uses `image`'s baseline encoder. Sharp's `jpeg({ quality })` is non-progressive (matched
//! here), 4:2:0 chroma, and `optimiseCoding: true`. This encoder has no subsampling or Huffman
//! knobs — it writes 4:4:4 with the standard tables — so a Sharp digest is not reachable. Quality
//! still uses libjpeg's scale, and the ladder keeps the source dimensions.

use std::io::Cursor;

use image::imageops::FilterType;
use image::{
    AnimationDecoder, DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat,
    ImageReader,
};

use super::{AttachmentError, Limits};

/// Default total-pixel budget for a stored normalized image (`2048²`).
pub const DEFAULT_NORMALIZED_MAX_PIXELS: u64 = 2048 * 2048;

/// Default long-edge cap applied after the pixel budget.
pub const DEFAULT_NORMALIZED_MAX_DIMENSION: u64 = 8192;

/// Default encoded-byte target for the quality ladder (`4 MiB`).
pub const DEFAULT_NORMALIZED_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Common long-edge used when projecting an image into a model request envelope.
pub const DEFAULT_REQUEST_LONG_EDGE: u64 = 1568;

/// JPEG and WebP qualities tried until the byte target fits, highest first.
pub(crate) const ENCODING_QUALITIES: &[u8] = &[85, 75, 60];

/// Sharp's fixed lossy-WebP effort. libwebp calls the same knob `method` (0 = fastest).
pub(crate) const WEBP_ENCODING_EFFORT: i32 = 0;

/// Deployment-resolved policy for the persisted normalized attachment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NormalizationPolicy {
    /// Total-pixel budget; larger sources are downscaled proportionally.
    pub max_pixels: u64,
    /// Long-edge cap in pixels applied after the total-pixel budget.
    pub max_dimension: u64,
    /// Encoded-byte target for the quality ladder.
    pub max_bytes: u64,
}

impl Default for NormalizationPolicy {
    fn default() -> Self {
        Self {
            max_pixels: DEFAULT_NORMALIZED_MAX_PIXELS,
            max_dimension: DEFAULT_NORMALIZED_MAX_DIMENSION,
            max_bytes: DEFAULT_NORMALIZED_MAX_BYTES,
        }
    }
}

/// Normalized bytes beside the facts recorded by a durable reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizedImage {
    /// Encoded image bytes.
    pub data: Vec<u8>,
    /// Canonical media type of `data`.
    pub media_type: String,
    /// Pixel width of the encoded image.
    pub width: u64,
    /// Pixel height of the encoded image.
    pub height: u64,
}

/// Oriented source facts used by pass-through and the quality ladder.
#[allow(
    clippy::struct_excessive_bools,
    reason = "these are independent raster facts, not a flag enum"
)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourceFacts {
    /// Detected container type.
    pub media_type: String,
    /// Width after EXIF orientation.
    pub width: u64,
    /// Height after EXIF orientation.
    pub height: u64,
    /// More than one frame.
    pub animated: bool,
    /// Descriptive metadata, a profile, or an orientation tag.
    pub carries_metadata: bool,
    /// 8-bit samples.
    pub depth_uchar: bool,
    /// sRGB (or sRGBA) interpretation.
    pub space_srgb: bool,
    /// The source declares an alpha plane.
    pub has_alpha: bool,
}

/// Why normalization refused to produce durable bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizeError {
    /// Human-readable refusal reason.
    pub message: String,
}

impl std::fmt::Display for NormalizeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for NormalizeError {}

/// Raster admitted and normalized, ready to publish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AdmittedRaster {
    /// Normalized bytes.
    pub data: Vec<u8>,
    /// Media type of `data`.
    pub media_type: String,
    /// Encoded width.
    pub width: u64,
    /// Encoded height.
    pub height: u64,
    /// Orientation-applied input size when normalization changed the raster.
    pub original: Option<(u64, u64)>,
}

/// Aspect-preserving integer dimensions within a total-pixel budget (DSH `requestImageDimensions`).
#[must_use]
pub fn request_image_dimensions(width: u64, height: u64, max_pixels: u64) -> (u64, u64) {
    if width == 0 || height == 0 || max_pixels == 0 {
        return (width.max(1), height.max(1));
    }
    request_image_dimensions_box(width, height, Some(max_pixels), None, None)
}

/// `requestImageDimensions` with optional maximum width and height.
///
/// `None` is the upstream default of no cap on that axis (`Infinity`). Small images are not enlarged.
#[must_use]
pub fn request_image_dimensions_box(
    width: u64,
    height: u64,
    max_pixels: Option<u64>,
    max_width: Option<u64>,
    max_height: Option<u64>,
) -> (u64, u64) {
    if width == 0 || height == 0 {
        return (width.max(1), height.max(1));
    }
    let pixels_ok = max_pixels.is_none_or(|limit| width.saturating_mul(height) <= limit);
    let width_ok = max_width.is_none_or(|limit| width <= limit);
    let height_ok = max_height.is_none_or(|limit| height <= limit);
    if pixels_ok && width_ok && height_ok {
        return (width, height);
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "pixel counts used here are far below 2^53"
    )]
    let scale = {
        let mut scale = 1.0_f64;
        if let Some(limit) = max_pixels {
            let area = (width as f64) * (height as f64);
            if area > 0.0 {
                scale = scale.min(((limit as f64) / area).sqrt());
            }
        }
        if let Some(limit) = max_width {
            scale = scale.min((limit as f64) / (width as f64));
        }
        if let Some(limit) = max_height {
            scale = scale.min((limit as f64) / (height as f64));
        }
        scale
    };
    if scale >= 1.0 {
        return (width, height);
    }
    project_scaled(width, height, scale, max_pixels.unwrap_or(u64::MAX))
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "projected pixel edges are positive and far below 2^53"
)]
fn project_scaled(width: u64, height: u64, scale: f64, max_pixels: u64) -> (u64, u64) {
    if width >= height {
        let mut projected_width = ((width as f64) * scale).floor().max(1.0) as u64;
        let mut projected_height =
            round_half_away(projected_width as f64 * height as f64 / width as f64);
        while projected_width.saturating_mul(projected_height) > max_pixels && projected_width > 1 {
            projected_width -= 1;
            projected_height =
                round_half_away(projected_width as f64 * height as f64 / width as f64);
        }
        (projected_width, projected_height)
    } else {
        let mut projected_height = ((height as f64) * scale).floor().max(1.0) as u64;
        let mut projected_width =
            round_half_away(projected_height as f64 * width as f64 / height as f64);
        while projected_width.saturating_mul(projected_height) > max_pixels && projected_height > 1
        {
            projected_height -= 1;
            projected_width =
                round_half_away(projected_height as f64 * width as f64 / height as f64);
        }
        (projected_width, projected_height)
    }
}

/// `Math.round` for a non-negative pixel edge, floored at 1.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the rounded edge is a non-negative pixel count below 2^53"
)]
fn round_half_away(value: f64) -> u64 {
    value.round().max(1.0) as u64
}

/// Scales `(width, height)` so the longest edge equals `long_edge` (DSH `longEdgeDimensions`).
#[must_use]
pub fn long_edge_dimensions(width: u64, height: u64, long_edge: u64) -> (u64, u64) {
    if long_edge == 0 || long_edge >= width.max(height) {
        return (width, height);
    }
    #[allow(clippy::cast_precision_loss, reason = "pixel counts are below 2^53")]
    if width >= height {
        let scaled_h = round_half_away((long_edge as f64) * (height as f64) / (width as f64));
        (long_edge, scaled_h)
    } else {
        let scaled_w = round_half_away((long_edge as f64) * (width as f64) / (height as f64));
        (scaled_w, long_edge)
    }
}

/// Scales `(width, height)` proportionally so the longest edge does not exceed `max_edge`.
#[must_use]
pub fn normalize_image_dimensions(width: u64, height: u64, max_edge: u64) -> (u64, u64) {
    long_edge_dimensions(width, height, max_edge)
}

/// Dimensions under the total-pixel budget, then the long-edge cap.
///
/// The long-edge cap floors both axes by the same scale. Rounding only the short edge would
/// disagree with upstream `initialDimensions` whenever the scale is not a reciprocal integer.
#[must_use]
pub fn initial_dimensions(width: u64, height: u64, policy: &NormalizationPolicy) -> (u64, u64) {
    let (budgeted_w, budgeted_h) = request_image_dimensions(width, height, policy.max_pixels);
    let long_edge = budgeted_w.max(budgeted_h);
    if long_edge <= policy.max_dimension || long_edge == 0 {
        return (budgeted_w, budgeted_h);
    }
    #[allow(clippy::cast_precision_loss, reason = "pixel counts are below 2^53")]
    let scale = (policy.max_dimension as f64) / (long_edge as f64);
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "floored edges are positive pixel counts below 2^53"
    )]
    let width = ((budgeted_w as f64) * scale).floor().max(1.0) as u64;
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "floored edges are positive pixel counts below 2^53"
    )]
    let height = ((budgeted_h as f64) * scale).floor().max(1.0) as u64;
    (width, height)
}

pub(crate) fn can_pass_through(
    facts: &SourceFacts,
    bytes: u64,
    policy: &NormalizationPolicy,
) -> bool {
    facts.media_type != "image/gif"
        && !facts.animated
        && !facts.carries_metadata
        && facts.depth_uchar
        && facts.space_srgb
        && bytes <= policy.max_bytes
        && facts.width.saturating_mul(facts.height) <= policy.max_pixels
        && facts.width.max(facts.height) <= policy.max_dimension
}

fn normalize_failure(message: impl Into<String>) -> NormalizeError {
    NormalizeError {
        message: message.into(),
    }
}

/// Decode, orient, and normalize one admitted raster.
///
/// # Errors
///
/// Returns an [`AttachmentError`] when the bytes are empty, the wrong type, over a limit, or cannot
/// be re-encoded. The code matches the upstream admission failure.
pub(crate) fn admit_raster(
    data: &[u8],
    declared: &str,
    limits: &Limits,
    policy: &NormalizationPolicy,
) -> Result<AdmittedRaster, AttachmentError> {
    if data.is_empty() {
        return Err(AttachmentError::NotAnImage);
    }
    let bytes = u64::try_from(data.len()).unwrap_or(u64::MAX);
    if bytes > limits.max_image_bytes {
        return Err(AttachmentError::ImageTooLarge {
            bytes,
            limit: limits.max_image_bytes,
        });
    }
    let facts = inspect_source(data, declared)?;
    if facts.width.saturating_mul(facts.height) > limits.max_image_pixels {
        return Err(AttachmentError::TooManyPixels);
    }
    if facts.width.max(facts.height) > limits.max_image_dimension {
        return Err(AttachmentError::DimensionTooLarge);
    }
    let normalized =
        normalize_facts(data, &facts, policy).map_err(|error| AttachmentError::WriteFailed {
            reason: error.message,
        })?;
    let original = (facts.width != normalized.width || facts.height != normalized.height)
        .then_some((facts.width, facts.height));
    Ok(AdmittedRaster {
        data: normalized.data,
        media_type: normalized.media_type,
        width: normalized.width,
        height: normalized.height,
        original,
    })
}

/// Produce the persisted normalized version of one admitted image.
///
/// # Errors
///
/// Returns [`NormalizeError`] when the bytes cannot be decoded or re-encoded.
pub fn normalize_image(
    data: &[u8],
    media_type: &str,
    _width: u64,
    _height: u64,
    policy: &NormalizationPolicy,
) -> Result<NormalizedImage, NormalizeError> {
    let facts =
        inspect_source(data, media_type).map_err(|error| normalize_failure(error.to_string()))?;
    normalize_facts(data, &facts, policy)
}

fn normalize_facts(
    data: &[u8],
    facts: &SourceFacts,
    policy: &NormalizationPolicy,
) -> Result<NormalizedImage, NormalizeError> {
    if can_pass_through(facts, u64::try_from(data.len()).unwrap_or(u64::MAX), policy) {
        return Ok(NormalizedImage {
            data: data.to_vec(),
            media_type: facts.media_type.clone(),
            width: facts.width,
            height: facts.height,
        });
    }
    let oriented = decode_oriented(data, &facts.media_type)?;
    let (target_w, target_h) = initial_dimensions(facts.width, facts.height, policy);
    let resized = resize_to(&oriented, target_w, target_h);
    // GIF alpha is not compared against the encoded result upstream (`expectedAlpha` is undefined).
    let alpha = facts.media_type != "image/gif" && facts.has_alpha;
    let encoded = encode_ladder(&resized, alpha, policy.max_bytes)?;
    verify_encoded(&encoded, alpha)?;
    Ok(encoded)
}

fn verify_encoded(image: &NormalizedImage, expect_alpha: bool) -> Result<(), NormalizeError> {
    let facts = inspect_source(&image.data, &image.media_type)
        .map_err(|error| normalize_failure(error.to_string()))?;
    let alpha_ok = !expect_alpha || facts.has_alpha || image.media_type == "image/webp";
    if facts.media_type != image.media_type
        || facts.width != image.width
        || facts.height != image.height
        || facts.animated
        || facts.carries_metadata
        || !facts.depth_uchar
        || !facts.space_srgb
        || !alpha_ok
    {
        return Err(normalize_failure(
            "Image normalization did not produce a single-frame 8-bit sRGB image with matching metadata.",
        ));
    }
    Ok(())
}

/// Width and height after EXIF orientation, which is the size `originalDimensions` compares.
pub(crate) fn oriented_dimensions(
    data: &[u8],
    media_type: &str,
) -> Result<(u64, u64), AttachmentError> {
    let facts = inspect_source(data, media_type)?;
    Ok((facts.width, facts.height))
}

fn inspect_source(data: &[u8], declared: &str) -> Result<SourceFacts, AttachmentError> {
    if data.is_empty() {
        return Err(AttachmentError::NotAnImage);
    }
    let Some(detected) = super::detect_media_type(data) else {
        return Err(AttachmentError::NotAnImage);
    };
    if detected != declared {
        return Err(AttachmentError::MediaTypeMismatch {
            declared: declared.to_owned(),
            detected: detected.to_owned(),
        });
    }
    let header = header_facts(data, detected).ok_or(AttachmentError::NotAnImage)?;
    // A full decode is the admission proof that the raster is not merely a matching header.
    let oriented = decode_oriented(data, detected).map_err(|_| AttachmentError::NotAnImage)?;
    let (width, height) = (u64::from(oriented.width()), u64::from(oriented.height()));
    if width == 0 || height == 0 {
        return Err(AttachmentError::NotAnImage);
    }
    Ok(SourceFacts {
        media_type: detected.to_owned(),
        width,
        height,
        animated: header.animated,
        carries_metadata: header.carries_metadata,
        depth_uchar: header.depth_uchar,
        space_srgb: header.space_srgb,
        has_alpha: header.has_alpha,
    })
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "these are independent header facts, not a flag enum"
)]
struct HeaderFacts {
    animated: bool,
    carries_metadata: bool,
    depth_uchar: bool,
    space_srgb: bool,
    has_alpha: bool,
}

fn header_facts(data: &[u8], media_type: &str) -> Option<HeaderFacts> {
    match media_type {
        "image/png" => png_facts(data),
        "image/jpeg" => jpeg_facts(data),
        "image/webp" => webp_facts(data),
        "image/gif" => Some(HeaderFacts {
            animated: gif_frame_count(data) > 1,
            carries_metadata: true,
            depth_uchar: true,
            space_srgb: true,
            has_alpha: gif_has_transparency(data),
        }),
        _ => None,
    }
}

fn png_facts(data: &[u8]) -> Option<HeaderFacts> {
    if data.len() < 33 || &data[0..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut offset = 8usize;
    let mut bit_depth = 8u8;
    let mut color_type = 2u8;
    let mut animated = false;
    let mut metadata = false;
    let mut trns = false;
    let mut saw_ihdr = false;
    while offset + 12 <= data.len() {
        let length = u32::from_be_bytes(data[offset..offset + 4].try_into().ok()?) as usize;
        let kind = &data[offset + 4..offset + 8];
        let data_at = offset + 8;
        if data_at + length + 4 > data.len() {
            break;
        }
        match kind {
            b"IHDR" if length >= 10 => {
                bit_depth = data[data_at + 8];
                color_type = data[data_at + 9];
                saw_ihdr = true;
            }
            b"acTL" => animated = true,
            b"iCCP" | b"eXIf" | b"tEXt" | b"zTXt" | b"iTXt" | b"tIME" => metadata = true,
            b"tRNS" => trns = true,
            b"IEND" => break,
            _ => {}
        }
        offset = data_at + length + 4;
    }
    if !saw_ihdr {
        return None;
    }
    let has_alpha = matches!(color_type, 4 | 6) || trns;
    let space_srgb = matches!(color_type, 2 | 3 | 6);
    Some(HeaderFacts {
        animated,
        carries_metadata: metadata,
        depth_uchar: bit_depth == 8,
        space_srgb,
        has_alpha,
    })
}

fn jpeg_facts(data: &[u8]) -> Option<HeaderFacts> {
    if data.len() < 4 || data[0] != 0xff || data[1] != 0xd8 {
        return None;
    }
    let mut metadata = false;
    let mut precision = 8u8;
    let mut components = 3u8;
    let mut saw_sof = false;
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
        if marker == 0xda {
            break;
        }
        if pos + 2 > data.len() {
            break;
        }
        let segment_len = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
        if segment_len < 2 || pos + segment_len > data.len() {
            break;
        }
        // COM, APP1 (EXIF/XMP), APP2 (ICC), APP13 (IPTC/Photoshop), APP14 (Adobe).
        if marker == 0xfe || matches!(marker, 0xe1 | 0xe2 | 0xed | 0xee) {
            metadata = true;
        }
        let is_sof = matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf);
        if is_sof && segment_len >= 8 {
            precision = data[pos + 2];
            components = data[pos + 7];
            saw_sof = true;
        }
        pos += segment_len;
    }
    if !saw_sof {
        return None;
    }
    Some(HeaderFacts {
        animated: false,
        carries_metadata: metadata,
        depth_uchar: precision == 8,
        space_srgb: components == 3,
        has_alpha: false,
    })
}

fn webp_facts(data: &[u8]) -> Option<HeaderFacts> {
    if data.len() < 21 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return None;
    }
    let mut metadata = false;
    let mut animated = false;
    let mut has_alpha = false;
    let mut offset = 12usize;
    while offset + 8 <= data.len() {
        let kind = &data[offset..offset + 4];
        let size = u32::from_le_bytes(data[offset + 4..offset + 8].try_into().ok()?) as usize;
        let body = offset + 8;
        if body + size > data.len() {
            break;
        }
        match kind {
            b"VP8X" if size >= 1 => {
                let flags = data[body];
                has_alpha |= flags & 0x10 != 0;
                metadata |= flags & (0x20 | 0x08 | 0x04) != 0;
                animated |= flags & 0x02 != 0;
            }
            b"VP8L" if size >= 5 && data[body] == 0x2f => {
                let bits = u32::from_le_bytes(data[body + 1..body + 5].try_into().ok()?);
                has_alpha |= (bits >> 28) & 1 == 1;
            }
            b"ANIM" | b"ANMF" => animated = true,
            b"EXIF" | b"XMP " | b"ICCP" => metadata = true,
            _ => {}
        }
        offset = body + size + (size & 1);
    }
    Some(HeaderFacts {
        animated,
        carries_metadata: metadata,
        depth_uchar: true,
        space_srgb: !metadata,
        has_alpha,
    })
}

fn gif_frame_count(data: &[u8]) -> usize {
    let Ok(decoder) = image::codecs::gif::GifDecoder::new(Cursor::new(data)) else {
        return 1;
    };
    decoder.into_frames().flatten().count().max(1)
}

fn gif_has_transparency(data: &[u8]) -> bool {
    if data.len() < 13 || (&data[0..6] != b"GIF87a" && &data[0..6] != b"GIF89a") {
        return false;
    }
    let mut index = 13usize;
    let packed = data[10];
    if packed & 0x80 != 0 {
        let colors = 3usize * (1usize << ((packed & 0x07) + 1));
        index = index.saturating_add(colors);
    }
    while index < data.len() {
        match data[index] {
            0x21 => {
                if index + 1 >= data.len() {
                    break;
                }
                let label = data[index + 1];
                if label == 0xf9 && index + 3 < data.len() && data[index + 3] & 0x01 != 0 {
                    return true;
                }
                index += 2;
                while index < data.len() {
                    let size = usize::from(data[index]);
                    index += 1;
                    if size == 0 || index + size > data.len() {
                        break;
                    }
                    index += size;
                }
            }
            0x2c => {
                if index + 10 > data.len() {
                    break;
                }
                let image_packed = data[index + 9];
                index += 10;
                if image_packed & 0x80 != 0 {
                    let colors = 3usize * (1usize << ((image_packed & 0x07) + 1));
                    index = index.saturating_add(colors);
                }
                index = index.saturating_add(1);
                while index < data.len() {
                    let size = usize::from(data[index]);
                    index += 1;
                    if size == 0 {
                        break;
                    }
                    if index + size > data.len() {
                        return false;
                    }
                    index += size;
                }
            }
            _ => break,
        }
    }
    false
}

fn decode_oriented(data: &[u8], media_type: &str) -> Result<DynamicImage, NormalizeError> {
    let format = match media_type {
        "image/png" => ImageFormat::Png,
        "image/jpeg" => ImageFormat::Jpeg,
        "image/webp" => ImageFormat::WebP,
        "image/gif" => ImageFormat::Gif,
        _ => {
            return Err(normalize_failure(
                "The image could not be converted to the normalized 8-bit sRGB form.",
            ));
        }
    };
    let mut reader = ImageReader::new(Cursor::new(data));
    reader.set_format(format);
    reader.no_limits();
    let mut decoder = reader.into_decoder().map_err(|error| {
        normalize_failure(format!(
            "The image could not be converted to the normalized 8-bit sRGB form: {error}"
        ))
    })?;
    let mut orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    // JPEG and WebP decoders report EXIF orientation themselves. PNG's default path only sees an
    // `eXIf` chunk once the decoder has consumed it, so a chunk after `IDAT` is still invisible
    // here. The container scan below reads that chunk. A missing or invalid tag stays
    // `NoTransforms`; nothing is guessed.
    if orientation == image::metadata::Orientation::NoTransforms
        && let Ok(Some(chunk)) = decoder.exif_metadata()
        && let Some(parsed) = exif_orientation(&chunk)
    {
        orientation = parsed;
    }
    if orientation == image::metadata::Orientation::NoTransforms
        && let Some(parsed) = container_exif(data, media_type).and_then(exif_orientation)
    {
        orientation = parsed;
    }
    let mut image = DynamicImage::from_decoder(decoder).map_err(|error| {
        normalize_failure(format!(
            "The image could not be converted to the normalized 8-bit sRGB form: {error}"
        ))
    })?;
    image.apply_orientation(orientation);
    Ok(image)
}

/// Raw EXIF payload from a PNG `eXIf` chunk or a WebP `EXIF` chunk.
///
/// PNG chunk CRCs are checked first. A broken chunk yields `None` so a bad tag is not applied.
/// WebP has no per-chunk CRC; the TIFF parser rejects a payload that is not a real orientation.
fn container_exif<'a>(data: &'a [u8], media_type: &str) -> Option<&'a [u8]> {
    match media_type {
        "image/png" => png_exif_payload(data),
        "image/webp" => webp_exif_payload(data),
        _ => None,
    }
}

fn png_exif_payload(data: &[u8]) -> Option<&[u8]> {
    if data.len() < 8 || &data[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut offset = 8usize;
    while offset + 12 <= data.len() {
        let length = u32::from_be_bytes(data[offset..offset + 4].try_into().ok()?) as usize;
        let kind_at = offset + 4;
        let data_at = offset + 8;
        let crc_at = data_at.checked_add(length)?;
        if crc_at + 4 > data.len() {
            return None;
        }
        let typed = &data[kind_at..crc_at];
        let expected = u32::from_be_bytes(data[crc_at..crc_at + 4].try_into().ok()?);
        if png_crc32(typed) != expected {
            return None;
        }
        let kind = &data[kind_at..kind_at + 4];
        if kind == b"eXIf" {
            return Some(&data[data_at..crc_at]);
        }
        if kind == b"IEND" {
            return None;
        }
        offset = crc_at + 4;
    }
    None
}

fn webp_exif_payload(data: &[u8]) -> Option<&[u8]> {
    if data.len() < 12 || &data[..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return None;
    }
    let mut offset = 12usize;
    while offset + 8 <= data.len() {
        let kind = &data[offset..offset + 4];
        let size = u32::from_le_bytes(data[offset + 4..offset + 8].try_into().ok()?) as usize;
        let data_at = offset + 8;
        let end = data_at.checked_add(size)?;
        if end > data.len() {
            return None;
        }
        if kind == b"EXIF" {
            return Some(&data[data_at..end]);
        }
        offset = end + (size & 1);
    }
    None
}

fn png_crc32(data: &[u8]) -> u32 {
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

/// Orientation tag 0x0112 from a TIFF EXIF blob, or from a JPEG `Exif\0\0` prefix in front of one.
///
/// `None` means the tag is absent or not a defined orientation. Callers leave the pixels alone.
fn exif_orientation(chunk: &[u8]) -> Option<image::metadata::Orientation> {
    image::metadata::Orientation::from_exif_chunk(chunk).or_else(|| {
        chunk
            .strip_prefix(b"Exif\0\0")
            .and_then(image::metadata::Orientation::from_exif_chunk)
    })
}

fn resize_to(image: &DynamicImage, width: u64, height: u64) -> DynamicImage {
    let target_w = u32::try_from(width).unwrap_or(u32::MAX);
    let target_h = u32::try_from(height).unwrap_or(u32::MAX);
    if image.width() == target_w && image.height() == target_h {
        return image.clone();
    }
    image.resize_exact(target_w, target_h, FilterType::Lanczos3)
}

/// Encode one raster at its current size through the quality ladder.
///
/// The smallest completed candidate is returned when none of them fit. The caller does not shrink
/// the raster further.
pub(crate) fn encode_ladder(
    image: &DynamicImage,
    alpha: bool,
    max_bytes: u64,
) -> Result<NormalizedImage, NormalizeError> {
    if alpha {
        let rgba = image.to_rgba8();
        let mut smallest: Option<Vec<u8>> = None;
        for &quality in ENCODING_QUALITIES {
            let candidate = encode_webp(
                rgba.as_raw(),
                rgba.width(),
                rgba.height(),
                f32::from(quality),
            )?;
            if u64::try_from(candidate.len()).unwrap_or(u64::MAX) <= max_bytes {
                return Ok(NormalizedImage {
                    data: candidate,
                    media_type: "image/webp".to_owned(),
                    width: u64::from(rgba.width()),
                    height: u64::from(rgba.height()),
                });
            }
            if smallest
                .as_ref()
                .is_none_or(|current| candidate.len() < current.len())
            {
                smallest = Some(candidate);
            }
        }
        return Ok(NormalizedImage {
            data: smallest.ok_or_else(|| {
                normalize_failure("image encoding requires at least one candidate")
            })?,
            media_type: "image/webp".to_owned(),
            width: u64::from(rgba.width()),
            height: u64::from(rgba.height()),
        });
    }
    let mut smallest: Option<Vec<u8>> = None;
    for &quality in ENCODING_QUALITIES {
        let candidate = encode_jpeg(image, quality)?;
        if u64::try_from(candidate.len()).unwrap_or(u64::MAX) <= max_bytes {
            return Ok(NormalizedImage {
                data: candidate,
                media_type: "image/jpeg".to_owned(),
                width: u64::from(image.width()),
                height: u64::from(image.height()),
            });
        }
        if smallest
            .as_ref()
            .is_none_or(|current| candidate.len() < current.len())
        {
            smallest = Some(candidate);
        }
    }
    Ok(NormalizedImage {
        data: smallest
            .ok_or_else(|| normalize_failure("image encoding requires at least one candidate"))?,
        media_type: "image/jpeg".to_owned(),
        width: u64::from(image.width()),
        height: u64::from(image.height()),
    })
}

fn encode_jpeg(image: &DynamicImage, quality: u8) -> Result<Vec<u8>, NormalizeError> {
    // Sharp's `jpeg({ quality })` is baseline (not progressive), 4:2:0, and `optimiseCoding: true`,
    // with mozjpeg trellis left off. `JpegEncoder` already writes a baseline SOF0 and scales the
    // standard luminance/chroma tables with libjpeg's quality formula. It does not expose chroma
    // subsampling or Huffman optimisation: every component is 4:4:4 and the tables are the Annex K
    // defaults. Those two missing knobs, plus a different DCT, are why the digest cannot match Sharp.
    let rgb = image.to_rgb8();
    let mut out = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .write_image(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|error| normalize_failure(format!("jpeg encode failed: {error}")))?;
    Ok(out)
}

fn encode_webp(
    rgba: &[u8],
    width: u32,
    height: u32,
    quality: f32,
) -> Result<Vec<u8>, NormalizeError> {
    webp_encode::encode_rgba(rgba, width, height, quality)
        .map_err(|error| normalize_failure(format!("webp encode failed: {error}")))
}

/// Lossy WebP through libwebp 1.3.2's config API (`WEBP_ENCODER_ABI_VERSION` 0x020f).
///
/// `WebPEncodeRGBA` always uses method 4. Sharp's effort 0 is `config.method = 0` after
/// `WebPConfigPreset(DEFAULT, quality)`, which is what libvips `webpsave` does for `effort`.
#[allow(
    unsafe_code,
    reason = "libwebp's C encoder is the lossy WebP quality ladder; the image crate only writes lossless WebP"
)]
mod webp_encode {
    /// libwebp 1.3.2 `WEBP_ENCODER_ABI_VERSION`.
    const ENCODER_ABI_VERSION: i32 = 0x020f;
    /// `WEBP_PRESET_DEFAULT`.
    const PRESET_DEFAULT: i32 = 0;
    /// Sharp's default `alphaQuality`.
    const ALPHA_QUALITY: i32 = 100;

    #[link(name = "libwebp.so.7", kind = "dylib", modifiers = "+verbatim")]
    unsafe extern "C" {
        fn WebPConfigInitInternal(
            config: *mut WebPConfig,
            preset: i32,
            quality: f32,
            abi_version: i32,
        ) -> i32;
        fn WebPValidateConfig(config: *const WebPConfig) -> i32;
        fn WebPPictureInitInternal(picture: *mut WebPPicture, abi_version: i32) -> i32;
        fn WebPPictureImportRGBA(picture: *mut WebPPicture, rgba: *const u8, stride: i32) -> i32;
        fn WebPEncode(config: *const WebPConfig, picture: *mut WebPPicture) -> i32;
        fn WebPPictureFree(picture: *mut WebPPicture);
        fn WebPMemoryWriterInit(writer: *mut WebPMemoryWriter);
        fn WebPMemoryWriterClear(writer: *mut WebPMemoryWriter);
        fn WebPMemoryWrite(data: *const u8, size: usize, picture: *const WebPPicture) -> i32;
    }

    /// `WebPConfig` from libwebp 1.3.2. Field order matches `src/webp/encode.h`.
    #[repr(C)]
    struct WebPConfig {
        lossless: i32,
        quality: f32,
        method: i32,
        image_hint: i32,
        target_size: i32,
        target_psnr: f32,
        segments: i32,
        sns_strength: i32,
        filter_strength: i32,
        filter_sharpness: i32,
        filter_type: i32,
        autofilter: i32,
        alpha_compression: i32,
        alpha_filtering: i32,
        alpha_quality: i32,
        pass: i32,
        show_compressed: i32,
        preprocessing: i32,
        partitions: i32,
        partition_limit: i32,
        emulate_jpeg_size: i32,
        thread_level: i32,
        low_memory: i32,
        near_lossless: i32,
        exact: i32,
        use_delta_palette: i32,
        use_sharp_yuv: i32,
        qmin: i32,
        qmax: i32,
    }

    /// `WebPMemoryWriter` from libwebp 1.3.2 (32 bytes on 64-bit).
    #[repr(C)]
    struct WebPMemoryWriter {
        mem: *mut u8,
        size: usize,
        max_size: usize,
        pad: [u32; 1],
    }

    /// `WebPPicture` from libwebp 1.3.2 (256 bytes on 64-bit). Only the fields the encoder fills
    /// are named; padding matches the header so `WebPPictureInitInternal` can write the struct.
    #[repr(C)]
    struct WebPPicture {
        use_argb: i32,
        colorspace: i32,
        width: i32,
        height: i32,
        y: *mut u8,
        u: *mut u8,
        v: *mut u8,
        y_stride: i32,
        uv_stride: i32,
        a: *mut u8,
        a_stride: i32,
        pad1: [u32; 2],
        argb: *mut u32,
        argb_stride: i32,
        pad2: [u32; 3],
        writer: Option<unsafe extern "C" fn(*const u8, usize, *const WebPPicture) -> i32>,
        custom_ptr: *mut core::ffi::c_void,
        extra_info_type: i32,
        extra_info: *mut u8,
        stats: *mut core::ffi::c_void,
        error_code: i32,
        progress_hook: Option<unsafe extern "C" fn(i32, *const WebPPicture) -> i32>,
        user_data: *mut core::ffi::c_void,
        pad3: [u32; 3],
        pad4: *mut u8,
        pad5: *mut u8,
        pad6: [u32; 8],
        memory_: *mut core::ffi::c_void,
        memory_argb_: *mut core::ffi::c_void,
        pad7: [*mut core::ffi::c_void; 2],
    }

    pub(super) fn encode_rgba(
        rgba: &[u8],
        width: u32,
        height: u32,
        quality: f32,
    ) -> Result<Vec<u8>, String> {
        encode_rgba_with_method(rgba, width, height, quality, super::WEBP_ENCODING_EFFORT)
    }

    pub(super) fn encode_rgba_with_method(
        rgba: &[u8],
        width: u32,
        height: u32,
        quality: f32,
        method: i32,
    ) -> Result<Vec<u8>, String> {
        debug_assert_eq!(core::mem::size_of::<WebPConfig>(), 116);
        debug_assert_eq!(core::mem::size_of::<WebPMemoryWriter>(), 32);
        debug_assert_eq!(core::mem::size_of::<WebPPicture>(), 256);
        debug_assert_eq!(core::mem::offset_of!(WebPConfig, method), 8);
        debug_assert_eq!(core::mem::offset_of!(WebPConfig, alpha_quality), 56);
        debug_assert_eq!(core::mem::offset_of!(WebPConfig, use_sharp_yuv), 104);
        debug_assert_eq!(core::mem::offset_of!(WebPPicture, argb), 72);
        debug_assert_eq!(core::mem::offset_of!(WebPPicture, writer), 96);
        debug_assert_eq!(core::mem::offset_of!(WebPPicture, memory_), 224);

        let stride = width
            .checked_mul(4)
            .ok_or_else(|| "webp dimensions overflow".to_owned())?;
        let expected = (stride as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| "webp buffer overflow".to_owned())?;
        if rgba.len() != expected || width == 0 || height == 0 {
            return Err(
                "webp encoder received a buffer that does not match its dimensions".to_owned(),
            );
        }
        let width_i = i32::try_from(width).map_err(|_| "webp dimensions overflow".to_owned())?;
        let height_i = i32::try_from(height).map_err(|_| "webp dimensions overflow".to_owned())?;
        let stride_i = i32::try_from(stride).map_err(|_| "webp dimensions overflow".to_owned())?;

        // The picture owns imported pixels and the writer owns the bitstream. Both are freed on
        // every path, including a refused encode.
        unsafe {
            let mut config = core::mem::zeroed::<WebPConfig>();
            if WebPConfigInitInternal(
                &raw mut config,
                PRESET_DEFAULT,
                quality,
                ENCODER_ABI_VERSION,
            ) == 0
            {
                return Err("libwebp rejected the encoder ABI".to_owned());
            }
            config.method = method;
            config.lossless = 0;
            config.alpha_quality = ALPHA_QUALITY;
            config.use_sharp_yuv = 0;
            if WebPValidateConfig(&raw const config) == 0 {
                return Err("libwebp rejected the WebP config".to_owned());
            }

            let mut picture = core::mem::zeroed::<WebPPicture>();
            if WebPPictureInitInternal(&raw mut picture, ENCODER_ABI_VERSION) == 0 {
                return Err("libwebp rejected the picture ABI".to_owned());
            }
            picture.use_argb = 1;
            picture.width = width_i;
            picture.height = height_i;

            let mut writer = core::mem::zeroed::<WebPMemoryWriter>();
            WebPMemoryWriterInit(&raw mut writer);
            picture.writer = Some(WebPMemoryWrite);
            picture.custom_ptr = (&raw mut writer).cast();

            if WebPPictureImportRGBA(&raw mut picture, rgba.as_ptr(), stride_i) == 0 {
                WebPPictureFree(&raw mut picture);
                WebPMemoryWriterClear(&raw mut writer);
                return Err("libwebp refused the raster".to_owned());
            }
            let encoded = WebPEncode(&raw const config, &raw mut picture);
            let error = picture.error_code;
            let bytes = if encoded != 0 && !writer.mem.is_null() && writer.size > 0 {
                Some(core::slice::from_raw_parts(writer.mem, writer.size).to_vec())
            } else {
                None
            };
            WebPPictureFree(&raw mut picture);
            WebPMemoryWriterClear(&raw mut writer);
            bytes.ok_or_else(|| format!("libwebp refused the raster (error {error})"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageFormat;

    fn tiny_png(width: u32, height: u32) -> Vec<u8> {
        let img = DynamicImage::new_rgb8(width, height);
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .expect("encode png");
        out
    }

    fn tiny_rgba(width: u32, height: u32) -> Vec<u8> {
        let img = DynamicImage::new_rgba8(width, height);
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .expect("encode png");
        out
    }

    #[test]
    fn request_dimensions_respect_pixel_budget() {
        let (width, height) = request_image_dimensions(4096, 4096, 800 * 800);
        assert!(width.saturating_mul(height) <= 800 * 800);
        assert_eq!((width, height), (800, 800));
    }

    #[test]
    fn request_dimensions_honor_optional_side_caps() {
        let (width, height) = request_image_dimensions_box(1000, 500, None, Some(100), None);
        assert_eq!((width, height), (100, 50));
        let unchanged = request_image_dimensions_box(40, 20, Some(10_000), Some(100), Some(100));
        assert_eq!(unchanged, (40, 20));
    }

    #[test]
    fn long_edge_rounds_short_side() {
        assert_eq!(long_edge_dimensions(8000, 40, 4096), (4096, 20));
        assert_eq!(long_edge_dimensions(320, 240, 320), (320, 240));
    }

    #[test]
    fn initial_dimensions_floor_both_axes() {
        let policy = NormalizationPolicy {
            max_pixels: DEFAULT_NORMALIZED_MAX_PIXELS,
            max_dimension: 8192,
            max_bytes: DEFAULT_NORMALIZED_MAX_BYTES,
        };
        assert_eq!(initial_dimensions(10_000, 100, &policy), (8192, 81));
        assert_ne!(
            initial_dimensions(10_000, 100, &policy),
            long_edge_dimensions(10_000, 100, 8192)
        );
    }

    #[test]
    fn pass_through_keeps_small_png() {
        let bytes = tiny_png(32, 24);
        let policy = NormalizationPolicy::default();
        let normalized = normalize_image(&bytes, "image/png", 32, 24, &policy).expect("normalize");
        assert_eq!(normalized.data, bytes);
        assert_eq!(normalized.media_type, "image/png");
        assert_eq!((normalized.width, normalized.height), (32, 24));
    }

    #[test]
    fn transparent_png_with_metadata_becomes_webp_and_is_not_shrunk_further() {
        let mut bytes = tiny_rgba(8, 8);
        // A tEXt chunk forces a re-encode; pass-through would keep the PNG.
        let text = b"Comment\0hi";
        let mut typed = b"tEXt".to_vec();
        typed.extend_from_slice(text);
        let mut chunk = Vec::new();
        chunk.extend_from_slice(&(u32::try_from(text.len()).unwrap_or(0)).to_be_bytes());
        chunk.extend_from_slice(&typed);
        chunk.extend_from_slice(&png_crc32(&typed).to_be_bytes());
        let end = bytes.len() - 12;
        bytes.splice(end..end, chunk);
        let policy = NormalizationPolicy {
            max_bytes: 1,
            ..NormalizationPolicy::default()
        };
        let normalized = normalize_image(&bytes, "image/png", 8, 8, &policy).expect("normalize");
        assert_eq!(normalized.media_type, "image/webp");
        assert_eq!((normalized.width, normalized.height), (8, 8));
        assert!(u64::try_from(normalized.data.len()).unwrap_or(0) > policy.max_bytes);
    }

    #[test]
    fn opaque_quality_ladder_keeps_smallest_without_halving_edges() {
        let mut image = image::RgbImage::new(48, 32);
        for (index, pixel) in image.pixels_mut().enumerate() {
            let value = u8::try_from(index % 251).unwrap_or(1);
            *pixel = image::Rgb([value, value.wrapping_mul(3), value.wrapping_add(17)]);
        }
        let dynamic = DynamicImage::ImageRgb8(image);
        let mut bytes = Vec::new();
        dynamic
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .expect("png");
        let policy = NormalizationPolicy {
            max_bytes: 32,
            ..NormalizationPolicy::default()
        };
        let normalized = normalize_image(&bytes, "image/png", 48, 32, &policy).expect("normalize");
        assert_eq!(normalized.media_type, "image/jpeg");
        assert_eq!((normalized.width, normalized.height), (48, 32));
        assert!(normalized.data.len() > 32);
    }

    #[test]
    fn jpeg_quality_ladder_keeps_dimensions_and_shrinks() {
        // Sharp's quality list is 85 / 75 / 60 on a baseline scan. The `image` encoder cannot
        // select 4:2:0 or optimised Huffman tables, so this pins the ladder and the dimensions
        // rather than a Sharp digest.
        let mut image = image::RgbImage::new(32, 24);
        for (index, pixel) in image.pixels_mut().enumerate() {
            let value = u8::try_from((index * 17) % 251).unwrap_or(1);
            *pixel = image::Rgb([value, value.wrapping_mul(3), 255 - value]);
        }
        let dynamic = DynamicImage::ImageRgb8(image);
        let mut previous = usize::MAX;
        for quality in ENCODING_QUALITIES {
            let bytes = encode_jpeg(&dynamic, *quality).expect("jpeg");
            let decoded = image::load_from_memory(&bytes).expect("decode jpeg");
            assert_eq!((decoded.width(), decoded.height()), (32, 24));
            assert!(
                bytes.windows(2).any(|marker| marker == [0xff, 0xc0]),
                "quality {quality} must stay baseline, matching Sharp progressive: false"
            );
            assert!(
                bytes.len() < previous,
                "quality {quality} did not shrink the previous ladder step"
            );
            previous = bytes.len();
        }
    }

    #[test]
    fn webp_effort_zero_differs_from_libwebp_default_method() {
        let mut rgba = vec![0u8; 16 * 16 * 4];
        for (index, pixel) in rgba.chunks_exact_mut(4).enumerate() {
            let value = u8::try_from((index * 13) % 251).unwrap_or(1);
            pixel[0] = value;
            pixel[1] = value.wrapping_mul(3);
            pixel[2] = 255 - value;
            pixel[3] = if index % 5 == 0 { 128 } else { 255 };
        }
        let effort_zero =
            webp_encode::encode_rgba_with_method(&rgba, 16, 16, 60.0, WEBP_ENCODING_EFFORT)
                .expect("effort 0");
        let default_method =
            webp_encode::encode_rgba_with_method(&rgba, 16, 16, 60.0, 4).expect("method 4");
        assert_ne!(effort_zero, default_method);
        assert!(effort_zero.starts_with(b"RIFF"));
        assert_eq!(&effort_zero[8..12], b"WEBP");
        assert_ne!(&effort_zero[12..16], b"VP8L");
        let decoded = image::load_from_memory(&effort_zero).expect("decode webp");
        assert_eq!((decoded.width(), decoded.height()), (16, 16));
    }

    #[test]
    fn png_exif_orientation_rotates_before_encode() {
        let mut image = image::RgbImage::new(2, 4);
        for y in 0..4 {
            image.put_pixel(0, y, image::Rgb([255, 0, 0]));
            image.put_pixel(1, y, image::Rgb([0, 0, 255]));
        }
        let mut bytes = Vec::new();
        DynamicImage::ImageRgb8(image)
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .expect("png");
        insert_png_exif(&mut bytes, 6);
        let admitted = admit_raster(
            &bytes,
            "image/png",
            &crate::attachment::Limits::default(),
            &NormalizationPolicy::default(),
        )
        .expect("admit");
        assert_eq!((admitted.width, admitted.height), (4, 2));
        assert!(admitted.original.is_none());
        assert_eq!(admitted.media_type, "image/jpeg");
    }

    #[test]
    fn webp_exif_prefix_orientation_rotates_before_encode() {
        let mut image = image::RgbImage::new(2, 4);
        for y in 0..4 {
            image.put_pixel(0, y, image::Rgb([255, 0, 0]));
            image.put_pixel(1, y, image::Rgb([0, 0, 255]));
        }
        let mut tiff = b"Exif\0\0".to_vec();
        tiff.extend_from_slice(&orientation_tiff(6));
        let mut bytes = Vec::new();
        let mut encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut bytes);
        image::ImageEncoder::set_exif_metadata(&mut encoder, tiff).expect("exif");
        encoder
            .encode(image.as_raw(), 2, 4, image::ExtendedColorType::Rgb8)
            .expect("webp");
        let admitted = admit_raster(
            &bytes,
            "image/webp",
            &crate::attachment::Limits::default(),
            &NormalizationPolicy::default(),
        )
        .expect("admit");
        assert_eq!((admitted.width, admitted.height), (4, 2));
        assert!(admitted.original.is_none());
    }

    #[test]
    fn invalid_png_exif_orientation_is_left_alone() {
        let mut bytes = tiny_png(2, 4);
        insert_png_exif(&mut bytes, 0);
        let admitted = admit_raster(
            &bytes,
            "image/png",
            &crate::attachment::Limits::default(),
            &NormalizationPolicy::default(),
        )
        .expect("admit");
        assert_eq!((admitted.width, admitted.height), (2, 4));
    }

    #[test]
    fn oversized_image_is_resized() {
        let bytes = tiny_png(3000, 2000);
        let policy = NormalizationPolicy {
            max_pixels: 100 * 100,
            max_dimension: 8192,
            max_bytes: DEFAULT_NORMALIZED_MAX_BYTES,
        };
        let normalized =
            normalize_image(&bytes, "image/png", 3000, 2000, &policy).expect("normalize");
        assert!(normalized.width.saturating_mul(normalized.height) <= 100 * 100);
        assert!(!normalized.data.is_empty());
        assert_eq!(normalized.media_type, "image/jpeg");
    }

    fn orientation_tiff(orientation: u16) -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(&[0x49, 0x49, 0x2a, 0x00]);
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&orientation.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff
    }

    fn insert_png_exif(bytes: &mut Vec<u8>, orientation: u16) {
        let tiff = orientation_tiff(orientation);
        let mut typed = b"eXIf".to_vec();
        typed.extend_from_slice(&tiff);
        let mut chunk = Vec::new();
        chunk.extend_from_slice(&u32::try_from(tiff.len()).unwrap_or(0).to_be_bytes());
        chunk.extend_from_slice(&typed);
        chunk.extend_from_slice(&png_crc32(&typed).to_be_bytes());
        let end = bytes.len() - 12;
        bytes.splice(end..end, chunk);
    }
}
