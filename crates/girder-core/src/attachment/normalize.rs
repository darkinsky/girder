//! Provider-independent image normalization aligned with DSH `attachment-local` storage policy.
//!
//! Durable attachments are resized under a total-pixel budget and a long-edge cap, then re-encoded
//! through a quality ladder so the stored bytes stay within a byte target. Sources that are already
//! single-frame, within every limit, and in a pass-through media type are kept byte-identical.

use std::io::Cursor;

use image::imageops::FilterType;
use image::{ColorType, DynamicImage, ImageEncoder, ImageReader};

/// Default total-pixel budget for a stored normalized image (`2048²`).
pub const DEFAULT_NORMALIZED_MAX_PIXELS: u64 = 2048 * 2048;

/// Default long-edge cap applied after the pixel budget.
pub const DEFAULT_NORMALIZED_MAX_DIMENSION: u64 = 8192;

/// Default encoded-byte target for the quality ladder (`4 MiB`).
pub const DEFAULT_NORMALIZED_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Common long-edge used when projecting an image into a model request envelope.
pub const DEFAULT_REQUEST_LONG_EDGE: u64 = 1568;

/// JPEG quality steps tried until the byte target fits (highest quality first).
const ENCODING_QUALITIES: &[u8] = &[85, 75, 60];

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

/// Why normalization refused to produce durable bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizeError {
    /// Human-readable refusal reason.
    pub message: String,
}

impl std::fmt::Display for NormalizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NormalizeError {}

/// Aspect-preserving integer dimensions within a total-pixel budget (DSH `requestImageDimensions`).
#[must_use]
pub fn request_image_dimensions(width: u64, height: u64, max_pixels: u64) -> (u64, u64) {
    if width == 0 || height == 0 || max_pixels == 0 {
        return (width.max(1), height.max(1));
    }
    let area = width.saturating_mul(height);
    if area <= max_pixels {
        return (width, height);
    }
    #[allow(clippy::cast_precision_loss)]
    let scale = ((max_pixels as f64) / (area as f64)).sqrt().min(1.0);
    if width >= height {
        let mut projected_width = ((width as f64) * scale).floor().max(1.0) as u64;
        let mut projected_height =
            (((projected_width as f64) * (height as f64) / (width as f64)).round()).max(1.0) as u64;
        while projected_width.saturating_mul(projected_height) > max_pixels && projected_width > 1 {
            projected_width -= 1;
            projected_height = (((projected_width as f64) * (height as f64) / (width as f64))
                .round())
            .max(1.0) as u64;
        }
        (projected_width, projected_height)
    } else {
        let mut projected_height = ((height as f64) * scale).floor().max(1.0) as u64;
        let mut projected_width = (((projected_height as f64) * (width as f64) / (height as f64))
            .round())
        .max(1.0) as u64;
        while projected_width.saturating_mul(projected_height) > max_pixels && projected_height > 1
        {
            projected_height -= 1;
            projected_width = (((projected_height as f64) * (width as f64) / (height as f64))
                .round())
            .max(1.0) as u64;
        }
        (projected_width, projected_height)
    }
}

/// Scales `(width, height)` so the longest edge equals `long_edge` (DSH `longEdgeDimensions`).
#[must_use]
pub fn long_edge_dimensions(width: u64, height: u64, long_edge: u64) -> (u64, u64) {
    if long_edge == 0 || long_edge >= width.max(height) {
        return (width, height);
    }
    if width >= height {
        let scaled_h =
            (((long_edge as f64) * (height as f64) / (width as f64)).round()).max(1.0) as u64;
        (long_edge, scaled_h)
    } else {
        let scaled_w =
            (((long_edge as f64) * (width as f64) / (height as f64)).round()).max(1.0) as u64;
        (scaled_w, long_edge)
    }
}

/// Scales `(width, height)` proportionally so the longest edge does not exceed `max_edge`.
#[must_use]
pub fn normalize_image_dimensions(width: u64, height: u64, max_edge: u64) -> (u64, u64) {
    long_edge_dimensions(width, height, max_edge)
}

/// Dimensions under the total-pixel budget, then the long-edge cap.
#[must_use]
pub fn initial_dimensions(width: u64, height: u64, policy: &NormalizationPolicy) -> (u64, u64) {
    let (budgeted_w, budgeted_h) = request_image_dimensions(width, height, policy.max_pixels);
    let long_edge = budgeted_w.max(budgeted_h);
    if long_edge <= policy.max_dimension {
        return (budgeted_w, budgeted_h);
    }
    long_edge_dimensions(budgeted_w, budgeted_h, policy.max_dimension)
}

fn can_pass_through(
    media_type: &str,
    width: u64,
    height: u64,
    bytes: usize,
    policy: &NormalizationPolicy,
) -> bool {
    matches!(media_type, "image/png" | "image/jpeg" | "image/webp")
        && u64::try_from(bytes).unwrap_or(u64::MAX) <= policy.max_bytes
        && width.saturating_mul(height) <= policy.max_pixels
        && width.max(height) <= policy.max_dimension
}

fn decode(data: &[u8]) -> Result<DynamicImage, NormalizeError> {
    let reader = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .map_err(|error| NormalizeError {
            message: format!("could not inspect image bytes: {error}"),
        })?;
    reader.decode().map_err(|error| NormalizeError {
        message: format!(
            "The image could not be converted to the normalized 8-bit sRGB form: {error}"
        ),
    })
}

fn buffer_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

fn has_alpha(image: &DynamicImage) -> bool {
    matches!(
        image.color(),
        ColorType::La8 | ColorType::Rgba8 | ColorType::La16 | ColorType::Rgba16
    )
}

fn encode_jpeg(image: &DynamicImage, quality: u8) -> Result<Vec<u8>, NormalizeError> {
    let rgb = image.to_rgb8();
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            ColorType::Rgb8.into(),
        )
        .map_err(|error| NormalizeError {
            message: format!("jpeg encode failed: {error}"),
        })?;
    Ok(out)
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, NormalizeError> {
    let rgba = image.to_rgba8();
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            ColorType::Rgba8.into(),
        )
        .map_err(|error| NormalizeError {
            message: format!("png encode failed: {error}"),
        })?;
    Ok(out)
}

fn encode_ladder(
    image: &DynamicImage,
    alpha: bool,
    max_bytes: u64,
) -> Result<(Vec<u8>, &'static str), NormalizeError> {
    if alpha {
        // DSH uses WebP for alpha; PNG preserves transparency without a native WebP encoder.
        let data = encode_png(image)?;
        return Ok((data, "image/png"));
    }
    let mut smallest: Option<Vec<u8>> = None;
    for &quality in ENCODING_QUALITIES {
        let candidate = encode_jpeg(image, quality)?;
        let len = u64::try_from(candidate.len()).unwrap_or(u64::MAX);
        if len <= max_bytes {
            return Ok((candidate, "image/jpeg"));
        }
        match &smallest {
            Some(current) if candidate.len() >= current.len() => {}
            _ => smallest = Some(candidate),
        }
    }
    Ok((
        smallest.ok_or_else(|| NormalizeError {
            message: "image encoding requires at least one candidate".to_owned(),
        })?,
        "image/jpeg",
    ))
}

fn resize_to(decoded: &DynamicImage, width: u64, height: u64) -> DynamicImage {
    decoded.resize_exact(
        u32::try_from(width).unwrap_or(u32::MAX),
        u32::try_from(height).unwrap_or(u32::MAX),
        FilterType::Triangle,
    )
}

/// Produce the persisted provider-independent normalized version of one admitted image.
///
/// # Errors
///
/// Returns [`NormalizeError`] when the bytes cannot be decoded or re-encoded.
pub fn normalize_image(
    data: &[u8],
    media_type: &str,
    width: u64,
    height: u64,
    policy: &NormalizationPolicy,
) -> Result<NormalizedImage, NormalizeError> {
    if can_pass_through(media_type, width, height, data.len(), policy) {
        return Ok(NormalizedImage {
            data: data.to_vec(),
            media_type: media_type.to_owned(),
            width,
            height,
        });
    }

    let decoded = decode(data)?;
    let (target_w, target_h) = initial_dimensions(width, height, policy);
    let resized =
        if u64::from(decoded.width()) == target_w && u64::from(decoded.height()) == target_h {
            decoded
        } else {
            resize_to(&decoded, target_w, target_h)
        };
    let alpha = has_alpha(&resized);
    let (encoded, out_type) = encode_ladder(&resized, alpha, policy.max_bytes)?;

    if u64::try_from(encoded.len()).unwrap_or(u64::MAX) > policy.max_bytes {
        let mut edge = target_w.max(target_h);
        let mut best = (encoded, out_type, target_w, target_h);
        let source = decode(data)?;
        while edge > 1 {
            edge = (edge / 2).max(1);
            let (w, h) = long_edge_dimensions(width, height, edge);
            let candidate_image = resize_to(&source, w, h);
            let alpha = has_alpha(&candidate_image);
            let (bytes, media) = encode_ladder(&candidate_image, alpha, policy.max_bytes)?;
            if bytes.len() < best.0.len() {
                best = (bytes, media, w, h);
            }
            if u64::try_from(best.0.len()).unwrap_or(u64::MAX) <= policy.max_bytes {
                break;
            }
        }
        return Ok(NormalizedImage {
            data: best.0,
            media_type: best.1.to_owned(),
            width: best.2,
            height: best.3,
        });
    }

    let (final_w, final_h) = buffer_dimensions(&encoded)
        .map(|(w, h)| (u64::from(w).max(1), u64::from(h).max(1)))
        .unwrap_or((target_w, target_h));

    Ok(NormalizedImage {
        data: encoded,
        media_type: out_type.to_owned(),
        width: final_w,
        height: final_h,
    })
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

    #[test]
    fn request_dimensions_respect_pixel_budget() {
        let (w, h) = request_image_dimensions(4096, 4096, 800 * 800);
        assert!(w.saturating_mul(h) <= 800 * 800);
        assert_eq!((w, h), (800, 800));
    }

    #[test]
    fn long_edge_rounds_short_side() {
        assert_eq!(long_edge_dimensions(8000, 40, 4096), (4096, 20));
        assert_eq!(long_edge_dimensions(320, 240, 320), (320, 240));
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
    }
}
