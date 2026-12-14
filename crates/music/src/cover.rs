//! Turns a picture the listener picked into a playlist cover a provider accepts, and picks the
//! size a cover server is asked for when a cover is drawn small.

use std::fmt;
use std::io::{Cursor, Read as _};
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::webp::WebPEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder as _, ImageError, ImageReader, Limits};

/// The largest picture Musicat reads before cropping, so a huge photo fails quickly instead of
/// holding hundreds of megabytes while it decodes.
const MAX_SOURCE: u64 = 40 * 1024 * 1024;
/// The largest width or height accepted while decoding a cover, so a small file declaring huge
/// dimensions is refused before allocating its pixel buffer.
const MAX_DECODE_SIDE: u32 = 16_384;
/// The largest decoded pixel buffer allowed while preparing a WebP cover.
const MAX_DECODE_ALLOC: u64 = 256 * 1024 * 1024;
/// How many bytes of a file are enough to tell what kind of picture it is.
const SNIFF: u64 = 64;
/// The JPEG qualities tried in turn until the cover fits a provider's byte limit.
const QUALITIES: [u8; 6] = [90, 82, 74, 66, 58, 50];
/// The smallest square side [`square_webp`] produces.
pub const WEBP_MIN_SIDE: u32 = 200;
/// The largest square side [`square_webp`] produces.
pub const WEBP_MAX_SIDE: u32 = 1024;
/// The largest encoded WebP cover [`square_webp`] produces.
pub const WEBP_MAX_BYTES: usize = 2 * 1024 * 1024;
/// The sides a cover server that scales to any size is asked for. Each is at most half again the
/// one before, so a thumbnail is never fetched more than half again as large as it is decoded,
/// and the server and the disk cache keep a handful of copies of each cover rather than one per
/// size it was ever drawn at.
const THUMBNAIL_SIDES: [u32; 10] = [64, 128, 192, 256, 384, 512, 768, 1024, 1536, 2048];

/// Why a file cannot become a cover. It travels in the `anyhow` chain, so a caller can tell
/// the listener's file apart from a provider that refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unusable {
    /// The file could not be opened or read.
    Unopenable,
    /// The file is larger than Musicat reads.
    TooLarge,
    /// The file is not a JPEG, PNG or WebP picture, or one too damaged to decode.
    NotAPicture,
}

impl fmt::Display for Unusable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unopenable => "the file cannot be read",
            Self::TooLarge => "the picture is too large",
            Self::NotAPicture => "the file is not a picture Musicat can read",
        })
    }
}

impl std::error::Error for Unusable {}

/// The [`Unusable`] somewhere in `error`'s chain, if the error is about the file.
pub fn unusable(error: &anyhow::Error) -> Option<Unusable> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref().copied())
}

/// Checks a file by its size and first bytes, without decoding it, so a wrong pick is
/// refused at once.
pub fn check_file(path: &Path) -> Result<(), Unusable> {
    let size = std::fs::metadata(path)
        .map_err(|_| Unusable::Unopenable)?
        .len();
    if size > MAX_SOURCE {
        return Err(Unusable::TooLarge);
    }
    let mut head = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(SNIFF).read_to_end(&mut head))
        .map_err(|_| Unusable::Unopenable)?;
    check(&head)
}

/// Whether `bytes` start like a picture [`square_jpeg`] or [`square_webp`] can decode.
fn check(bytes: &[u8]) -> Result<(), Unusable> {
    let format = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.format());
    match format {
        Some(format) if format.reading_enabled() => Ok(()),
        _ => Err(Unusable::NotAPicture),
    }
}

/// What a provider takes as a playlist cover: a square JPEG at most `side` pixels wide and at
/// most `bytes` long.
#[derive(Clone, Copy, Debug)]
pub struct CoverLimits {
    pub side: u32,
    pub bytes: usize,
}

/// Crops `source` to its centre square, scales it down to `limits.side` and encodes it as a
/// baseline JPEG small enough for `limits.bytes`. A picture smaller than the side keeps its
/// own size. Fails with [`Unusable`] when the bytes are not a picture Musicat can decode, and
/// otherwise when no quality fits.
pub fn square_jpeg(source: &[u8], limits: CoverLimits) -> Result<Vec<u8>> {
    if source.len() as u64 > MAX_SOURCE {
        return Err(Unusable::TooLarge.into());
    }
    check(source)?;
    let decoded = ImageReader::new(Cursor::new(source))
        .with_guessed_format()
        .map_err(|_| Unusable::NotAPicture)?
        .decode()
        .map_err(|_| Unusable::NotAPicture)?;
    let square = squared(decoded, limits.side);

    for quality in QUALITIES {
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, quality)
            .encode_image(&square)
            .context("cannot encode the cover")?;
        if out.len() <= limits.bytes {
            return Ok(out);
        }
    }
    bail!("the cover does not fit in {} bytes", limits.bytes)
}

/// Crops `source` to its centre square, fits its side within [`WEBP_MIN_SIDE`]..=[`WEBP_MAX_SIDE`],
/// strips embedded metadata and encodes it as WebP within [`WEBP_MAX_BYTES`], stepping the side
/// down toward [`WEBP_MIN_SIDE`] when needed. Fails with [`Unusable`] when the source exceeds the
/// read cap, exceeds decode bounds or cannot be decoded, and otherwise when even the smallest side
/// does not fit.
pub fn square_webp(source: &[u8]) -> Result<Vec<u8>> {
    square_webp_within(source, WEBP_MIN_SIDE, WEBP_MAX_SIDE, WEBP_MAX_BYTES)
}

/// The side to ask a cover server for so a cover decoded at `edge` pixels stays sharp: the
/// smallest of the thumbnail sides at or above `edge`. `None` when that is no smaller than the
/// `current` side the url already asks for, since a thumbnail is only ever a smaller copy.
pub fn thumbnail_side(edge: u32, current: u32) -> Option<u32> {
    THUMBNAIL_SIDES
        .into_iter()
        .find(|side| *side >= edge)
        .filter(|side| *side < current)
}

/// [`thumbnail_side`] for a server that fits the picture inside the square it is asked for
/// rather than filling it, so a picture up to 3:2 still covers `edge` on its shorter side.
pub fn fitted_thumbnail_side(edge: u32, current: u32) -> Option<u32> {
    thumbnail_side(edge.saturating_add(edge / 2), current)
}

fn square_webp_within(
    source: &[u8],
    min_side: u32,
    max_side: u32,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if source.len() as u64 > MAX_SOURCE {
        return Err(Unusable::TooLarge.into());
    }
    check(source)?;
    let decoded = decode_bounded(source)?;
    let edge = decoded.width().min(decoded.height());
    if edge == 0 {
        return Err(Unusable::NotAPicture.into());
    }
    let left = (decoded.width() - edge) / 2;
    let top = (decoded.height() - edge) / 2;
    let cropped = DynamicImage::ImageRgb8(decoded.crop_imm(left, top, edge, edge).to_rgb8());

    let mut side = edge.clamp(min_side, max_side);
    let base = match edge == side {
        true => cropped,
        false => cropped.resize_exact(side, side, FilterType::Lanczos3),
    };
    let out = encode_webp(&base)?;
    if out.len() <= max_bytes {
        return Ok(out);
    }
    while let Some(smaller) = next_side(side, min_side) {
        side = smaller;
        let resized = base.resize_exact(side, side, FilterType::Lanczos3);
        let out = encode_webp(&resized)?;
        if out.len() <= max_bytes {
            return Ok(out);
        }
    }
    bail!("the cover does not fit in {max_bytes} bytes")
}

/// Checks that a downloaded cover decodes before it can become a cache hit.
/// Run this on a blocking worker.
pub fn validate_webp(source: &[u8]) -> Result<()> {
    if image::guess_format(source).ok() != Some(image::ImageFormat::WebP) {
        return Err(Unusable::NotAPicture.into());
    }
    decode_bounded(source).map(drop)
}

fn decode_bounded(source: &[u8]) -> Result<DynamicImage> {
    let mut reader = ImageReader::new(Cursor::new(source))
        .with_guessed_format()
        .map_err(|_| Unusable::NotAPicture)?;
    let mut limits = decode_limits();
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(decode_error)?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err(Unusable::NotAPicture.into());
    }
    limits
        .check_dimensions(width, height)
        .map_err(decode_error)?;
    limits
        .reserve(decoder.total_bytes())
        .map_err(decode_error)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(decode_error)?;
    image.apply_orientation(orientation);
    Ok(image)
}

fn decode_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_SIDE);
    limits.max_image_height = Some(MAX_DECODE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

fn decode_error(error: ImageError) -> anyhow::Error {
    match error {
        ImageError::Limits(_) => Unusable::TooLarge.into(),
        _ => Unusable::NotAPicture.into(),
    }
}

fn encode_webp(image: &DynamicImage) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    image
        .write_with_encoder(WebPEncoder::new_lossless(&mut out))
        .context("cannot encode the cover")?;
    Ok(out)
}

fn next_side(side: u32, min_side: u32) -> Option<u32> {
    if side <= min_side {
        return None;
    }
    let smaller = (side * 4 / 5).min(side - 1);
    Some(smaller.max(min_side))
}

fn squared(image: DynamicImage, side: u32) -> DynamicImage {
    let edge = image.width().min(image.height());
    let left = (image.width() - edge) / 2;
    let top = (image.height() - edge) / 2;
    let cropped = image.crop_imm(left, top, edge, edge);
    let rgb = DynamicImage::ImageRgb8(cropped.to_rgb8());
    match edge > side {
        true => rgb.resize_exact(side, side, FilterType::Lanczos3),
        false => rgb,
    }
}

#[cfg(test)]
mod tests {
    use image::{ExtendedColorType, ImageEncoder as _, ImageFormat, Rgb, RgbImage};

    use super::*;

    fn png(image: &RgbImage) -> Vec<u8> {
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(image.clone())
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr = Vec::with_capacity(17);
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(&ihdr);
        bytes.extend_from_slice(&crc32(&ihdr).to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(b"IDAT");
        bytes.extend_from_slice(&crc32(b"IDAT").to_be_bytes());
        bytes
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = match crc & 1 != 0 {
                    true => (crc >> 1) ^ 0xedb8_8320,
                    false => crc >> 1,
                };
            }
        }
        !crc
    }

    /// A landscape picture is cropped to its centre square, keeping a side already within
    /// 200..=1024 and encoding as WebP.
    #[test]
    fn square_webp_center_crops_and_preserves_in_range_side() {
        let source = RgbImage::from_fn(600, 400, |x, _| {
            if x < 100 {
                Rgb([255, 0, 0])
            } else if x < 500 {
                Rgb([0, 200, 0])
            } else {
                Rgb([0, 0, 255])
            }
        });
        let webp = square_webp(&png(&source)).unwrap();
        assert_eq!(image::guess_format(&webp).unwrap(), ImageFormat::WebP);
        assert!(webp.len() <= WEBP_MAX_BYTES);
        let decoded = image::load_from_memory_with_format(&webp, ImageFormat::WebP)
            .unwrap()
            .to_rgb8();
        assert_eq!(decoded.dimensions(), (400, 400));
        assert_eq!(*decoded.get_pixel(0, 200), Rgb([0, 200, 0]));
        assert_eq!(*decoded.get_pixel(399, 200), Rgb([0, 200, 0]));
    }

    /// Pictures outside 200..=1024 are scaled into range: large ones down to 1024 and tiny ones up
    /// to 200.
    #[test]
    fn square_webp_clamps_dimensions_to_200_through_1024() {
        let small = RgbImage::from_pixel(80, 120, Rgb([20, 40, 60]));
        let small_webp = square_webp(&png(&small)).unwrap();
        let small_dims = ImageReader::new(Cursor::new(&small_webp))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!(small_dims, (WEBP_MIN_SIDE, WEBP_MIN_SIDE));

        let large = RgbImage::from_pixel(1400, 1200, Rgb([60, 40, 20]));
        let large_webp = square_webp(&png(&large)).unwrap();
        let large_dims = ImageReader::new(Cursor::new(&large_webp))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!(large_dims, (WEBP_MAX_SIDE, WEBP_MAX_SIDE));
    }

    /// Embedded EXIF and ICC metadata from the source are stripped from the WebP cover.
    #[test]
    fn square_webp_strips_embedded_metadata() {
        let img = RgbImage::from_pixel(240, 240, Rgb([10, 20, 30]));
        let mut with_meta = Vec::new();
        let mut encoder = WebPEncoder::new_lossless(&mut with_meta);
        encoder.set_exif_metadata(vec![1; 16]).unwrap();
        encoder.set_icc_profile(vec![2; 16]).unwrap();
        encoder
            .write_image(
                img.as_raw(),
                img.width(),
                img.height(),
                ExtendedColorType::Rgb8,
            )
            .unwrap();

        let cleaned = square_webp(&with_meta).unwrap();
        let mut decoder = ImageReader::new(Cursor::new(&cleaned))
            .with_guessed_format()
            .unwrap()
            .into_decoder()
            .unwrap();
        assert_eq!(decoder.exif_metadata().unwrap(), None);
        assert_eq!(decoder.icc_profile().unwrap(), None);
    }

    /// When lossless WebP at the starting side exceeds the byte budget, the side steps down until
    /// it fits, and fails when even the minimum side cannot fit.
    #[test]
    fn square_webp_resizes_down_to_fit_byte_budget() {
        let mut state = 0x1234_5678_9abc_def0u64;
        let noisy = RgbImage::from_fn(400, 400, |_, _| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            Rgb([
                (state >> 32) as u8,
                (state >> 40) as u8,
                (state >> 48) as u8,
            ])
        });
        let raw = png(&noisy);
        let full = square_webp(&raw).unwrap();
        let budget = full.len() / 2;
        let shrunk = square_webp_within(&raw, WEBP_MIN_SIDE, WEBP_MAX_SIDE, budget).unwrap();
        assert!(shrunk.len() <= budget);
        let (width, height) = ImageReader::new(Cursor::new(&shrunk))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!(width, height);
        assert!((WEBP_MIN_SIDE..400).contains(&width));

        assert!(square_webp_within(&raw, WEBP_MIN_SIDE, WEBP_MAX_SIDE, 16).is_err());
    }

    /// Bounded decode rejects dimension and allocation bombs before allocating their pixel buffer,
    /// and rejects unreadable bytes.
    #[test]
    fn square_webp_enforces_decode_bounds_and_rejects_non_images() {
        let huge_side = png_header(MAX_DECODE_SIDE + 1, 200);
        let error = square_webp(&huge_side).unwrap_err();
        assert_eq!(unusable(&error), Some(Unusable::TooLarge));

        let huge_alloc = png_header(12_000, 12_000);
        let error = square_webp(&huge_alloc).unwrap_err();
        assert_eq!(unusable(&error), Some(Unusable::TooLarge));

        let error = square_webp(b"not an image").unwrap_err();
        assert_eq!(unusable(&error), Some(Unusable::NotAPicture));
    }

    /// Existing JPEG cover conversion still crops, scales down, and encodes baseline JPEG.
    #[test]
    fn square_jpeg_behavior_is_preserved() {
        let source = RgbImage::from_pixel(300, 180, Rgb([100, 150, 200]));
        let jpeg = square_jpeg(
            &png(&source),
            CoverLimits {
                side: 128,
                bytes: 64 * 1024,
            },
        )
        .unwrap();
        assert_eq!(image::guess_format(&jpeg).unwrap(), ImageFormat::Jpeg);
        let dims = ImageReader::new(Cursor::new(&jpeg))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!(dims, (128, 128));
    }
}
