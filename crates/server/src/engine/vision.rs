use std::io::Cursor;

use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageFormat};

use crate::engine::llm::ImagePart;

pub const MAX_DIM: u32 = 1568;
pub const MAX_BYTES: usize = 1536 * 1024;
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: usize = 20 * 1024 * 1024;
const MIN_DIM: u32 = 320;
const MAX_PIXELS: u64 = 40_000_000;
const JPEG_QUALITY: u8 = 88;
const NOT_AN_IMAGE: &str = "the file is not a PNG, JPEG, GIF or WebP image";
const SIGNATURE_CONFLICT: &str = "the image signature and its decoded format disagree";

#[derive(Debug, Clone)]
pub struct PreparedImage {
    pub part: ImagePart,
    pub width: u32,
    pub height: u32,
}

#[must_use]
pub fn sniff(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.starts_with(b"RIFF")
        && data.len() >= 12
        && data.get(8..12) == Some(b"WEBP".as_slice())
    {
        Some("image/webp")
    } else {
        None
    }
}

pub fn prepare(data: &[u8], max_dim: u32) -> Result<PreparedImage, String> {
    if data.is_empty() {
        return Err("the image file is empty".to_owned());
    }
    if data.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "the image is {} B, above the 10 MiB per-image limit",
            data.len()
        ));
    }
    let signature = sniff(data).ok_or_else(|| NOT_AN_IMAGE.to_owned())?;
    let format = image::guess_format(data).map_err(|_| SIGNATURE_CONFLICT.to_owned())?;
    if mime_of(format) != Some(signature) {
        return Err(SIGNATURE_CONFLICT.to_owned());
    }
    let decoder = image::ImageReader::with_format(Cursor::new(data), format)
        .into_decoder()
        .map_err(|error| format!("cannot read the image header: {error}"))?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(format!(
            "invalid image size {width}x{height} (limit {MAX_PIXELS} pixels)"
        ));
    }
    let decoded = DynamicImage::from_decoder(decoder)
        .map_err(|error| format!("cannot decode the image: {error}"))?;
    let mut scale = max_dim.clamp(MIN_DIM, 4096);
    loop {
        let resized = fit(&decoded, scale);
        let (mime, bytes) = encode(&resized)?;
        if bytes.len() <= MAX_BYTES {
            return Ok(PreparedImage {
                part: ImagePart {
                    mime: mime.to_owned(),
                    base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
                },
                width: resized.width(),
                height: resized.height(),
            });
        }
        if scale == MIN_DIM {
            return Err("cannot fit the image within the encoded size limit".into());
        }
        scale = (scale * 4 / 5).max(MIN_DIM);
    }
}

fn mime_of(format: ImageFormat) -> Option<&'static str> {
    match format {
        ImageFormat::Png => Some("image/png"),
        ImageFormat::Jpeg => Some("image/jpeg"),
        ImageFormat::Gif => Some("image/gif"),
        ImageFormat::WebP => Some("image/webp"),
        _ => None,
    }
}

fn fit(image: &DynamicImage, max_dim: u32) -> std::borrow::Cow<'_, DynamicImage> {
    let (w, h) = (image.width(), image.height());
    if w <= max_dim && h <= max_dim {
        return std::borrow::Cow::Borrowed(image);
    }
    let scale = f64::from(max_dim) / f64::from(w.max(h));
    let nw = (f64::from(w) * scale).round().max(1.0) as u32;
    let nh = (f64::from(h) * scale).round().max(1.0) as u32;
    std::borrow::Cow::Owned(image.resize_exact(nw, nh, image::imageops::FilterType::CatmullRom))
}

fn encode(image: &DynamicImage) -> Result<(&'static str, Vec<u8>), String> {
    let png = encode_png(image)?;
    if png.len() <= MAX_BYTES {
        return Ok(("image/png", png));
    }
    Ok(("image/jpeg", encode_jpeg(image)?))
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, PngFilter::Adaptive)
        .write_image(
            image.as_bytes(),
            image.width(),
            image.height(),
            image.color().into(),
        )
        .map_err(|e| format!("cannot encode PNG: {e}"))?;
    Ok(out)
}

fn encode_jpeg(image: &DynamicImage) -> Result<Vec<u8>, String> {
    let rgb = image.to_rgb8();
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY)
        .encode(
            &rgb,
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("cannot encode JPEG: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gif(width: u32, height: u32) -> Vec<u8> {
        let frame = image::RgbaImage::from_fn(width, height, |x, _| {
            if x == 0 {
                image::Rgba([255, 255, 255, 255])
            } else {
                image::Rgba([0, 0, 0, 255])
            }
        });
        let mut out = Vec::new();
        image::codecs::gif::GifEncoder::new(&mut out)
            .encode(&frame, width, height, image::ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = DynamicImage::ImageRgb8(image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
        }));
        let mut out = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    fn noise_png(width: u32, height: u32) -> Vec<u8> {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let image = DynamicImage::ImageRgb8(image::RgbImage::from_fn(width, height, |_, _| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            image::Rgb([state as u8, (state >> 8) as u8, (state >> 16) as u8])
        }));
        let mut out = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    fn decode_prepared(prepared: &PreparedImage) -> DynamicImage {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&prepared.part.base64)
            .unwrap();
        image::load_from_memory(&bytes).unwrap()
    }

    #[test]
    fn small_images_are_passed_through() {
        let prepared = prepare(&png(64, 48), MAX_DIM).unwrap();
        assert_eq!(prepared.width, 64);
        assert_eq!(prepared.height, 48);
        assert_eq!(prepared.part.mime, "image/png");
        assert!(!prepared.part.base64.is_empty());
    }

    #[test]
    fn tiny_images_are_not_upscaled() {
        let prepared = prepare(&png(3, 2), 4096).unwrap();
        assert_eq!((prepared.width, prepared.height), (3, 2));
    }

    #[test]
    fn large_images_are_downscaled() {
        let prepared = prepare(&png(3000, 2000), MAX_DIM).unwrap();
        assert!(prepared.width <= MAX_DIM, "{}", prepared.width);
        assert!(prepared.height <= MAX_DIM, "{}", prepared.height);
        let ratio = f64::from(prepared.width) / f64::from(prepared.height);
        assert!((ratio - 1.5).abs() < 0.01, "{ratio}");
    }

    #[test]
    fn alpha_png_stays_png() {
        let image = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(32, 32, |x, y| {
            image::Rgba([x as u8, y as u8, 0, 128])
        }));
        let mut out = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        let prepared = prepare(&out, MAX_DIM).unwrap();
        assert_eq!(prepared.part.mime, "image/png");
    }

    #[test]
    fn rejects_garbage_and_empty_input() {
        assert!(prepare(&[], MAX_DIM).is_err());
        assert!(prepare(b"not an image at all", MAX_DIM).is_err());
    }

    #[test]
    fn base64_round_trips_to_decodable_bytes() {
        let prepared = prepare(&png(16, 16), MAX_DIM).unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&prepared.part.base64)
            .unwrap();
        assert!(image::load_from_memory(&decoded).is_ok());
    }

    #[test]
    fn sniff_recognises_every_supported_signature_and_rejects_junk() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(sniff(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00]), Some("image/jpeg"));
        assert_eq!(sniff(b"GIF87a\x01\x00"), Some("image/gif"));
        assert_eq!(sniff(b"GIF89a\x01\x00"), Some("image/gif"));
        assert_eq!(sniff(b"RIFF\x00\x00\x00\x00WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff(b""), None);
        assert_eq!(sniff(b"\x89PNG"), None);
        assert_eq!(sniff(&[0xFF, 0xD8]), None);
        assert_eq!(sniff(b"GIF88a\x01\x00"), None);
        assert_eq!(sniff(b"RIFF\x00\x00\x00\x00WAVEfmt "), None);
        assert_eq!(sniff(b"RIFF"), None);
        assert_eq!(sniff(b"not an image at all"), None);
        assert_eq!(
            prepare(b"not an image at all", MAX_DIM).unwrap_err(),
            NOT_AN_IMAGE
        );
    }

    #[test]
    fn a_gif_is_accepted() {
        let prepared = prepare(&gif(4, 4), MAX_DIM).unwrap();
        assert_eq!((prepared.width, prepared.height), (4, 4));
        assert_eq!(prepared.part.mime, "image/png");
        let image = decode_prepared(&prepared).to_rgb8();
        assert_eq!(image.dimensions(), (4, 4));
        assert_eq!(image.get_pixel(0, 0), &image::Rgb([255, 255, 255]));
        assert_eq!(image.get_pixel(1, 0), &image::Rgb([0, 0, 0]));
        assert_eq!(image.get_pixel(3, 3), &image::Rgb([0, 0, 0]));
    }

    #[test]
    fn an_image_above_the_per_image_cap_is_rejected() {
        let mut data = vec![0u8; MAX_IMAGE_BYTES + 1];
        data[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        let error = prepare(&data, MAX_DIM).unwrap_err();
        assert!(error.contains("10 MiB"), "{error}");
        assert!(error.contains(&data.len().to_string()), "{error}");
    }

    #[test]
    fn a_png_larger_than_the_byte_budget_falls_back_to_jpeg() {
        let data = noise_png(MAX_DIM, MAX_DIM);
        assert!(data.len() > MAX_BYTES, "{}", data.len());
        let prepared = prepare(&data, MAX_DIM).unwrap();
        assert_eq!(prepared.part.mime, "image/jpeg");
        assert!(
            base64::engine::general_purpose::STANDARD
                .decode(&prepared.part.base64)
                .unwrap()
                .len()
                <= MAX_BYTES
        );
    }

    #[test]
    fn the_longest_side_is_capped_at_1568() {
        let prepared = prepare(&png(4000, 1000), MAX_DIM).unwrap();
        assert!(prepared.width.max(prepared.height) <= MAX_DIM);
        let ratio = f64::from(prepared.width) / f64::from(prepared.height);
        assert!((ratio - 4.0).abs() < 0.01, "{ratio}");
    }
}
