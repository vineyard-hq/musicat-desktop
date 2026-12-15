use std::error::Error as _;
use std::io::{Cursor, ErrorKind};

use gpui::{App, Global, ImageCacheError, RenderImage};
use image::{
    AnimationDecoder, ColorType, DynamicImage, Frame, ImageDecoder, ImageError, ImageFormat,
    Limits, RgbaImage,
    codecs::{gif::GifDecoder, webp::WebPDecoder},
    imageops,
};

use crate::artwork::bgra;

/// The transparency a window takes when an image is first laid behind it. Any more and the
/// muted text is lost over a bright picture.
pub const WALLPAPER_TRANSPARENCY: f32 = 0.30;
/// The longest side a window background is held at, which a 4K screen fits inside and every
/// GPU takes as one texture.
const MAX_EDGE: u32 = 4096;
/// What the frames of an animated background may take together. Every frame is held decoded
/// and uploaded to the GPU once shown, so a long animation is kept at a lower resolution.
const ANIMATION_BYTES: usize = 128 * 1024 * 1024;
/// What holding one frame costs besides its pixels: the frame itself, its own allocation and its
/// place in the GPU atlas. Charged against `ANIMATION_BYTES` so tiny frames are not free.
const FRAME_OVERHEAD: usize = 1024;
/// The most frames an animated background may have. A minute at 50 frames a second fits, and
/// an animation of countless tiny frames is refused before it is held.
const MAX_FRAMES: usize = 4096;

/// Whether an image is laid behind the window, which is then opaque to the desktop. A surface
/// that thins its own alpha to let the desktop through has nothing behind it there and would
/// come out dark, so it asks here and lets the image through instead. The root keeps it current.
#[derive(Clone, Copy)]
pub struct Backed(bool);

impl Global for Backed {}

impl Backed {
    pub fn get(cx: &App) -> bool {
        cx.try_global::<Self>().is_some_and(|backed| backed.0)
    }

    /// Records whether the window has an image behind it, touching the global only when the
    /// answer changed so its observers run once per change.
    pub fn set(backed: bool, cx: &mut App) {
        if !cx.has_global::<Self>() || Self::get(cx) != backed {
            cx.set_global(Self(backed));
        }
    }
}

/// Decodes the image in `bytes` to lay behind a window on a screen of `room` device pixels.
///
/// The image is scaled down until it just covers the screen, so it is never held larger than
/// it can be drawn. An animated GIF or WebP keeps all of its frames, halved in size as often as
/// it takes to fit them in `ANIMATION_BYTES`.
pub fn wallpaper(bytes: &[u8], room: (u32, u32)) -> Result<RenderImage, ImageCacheError> {
    let started = std::time::Instant::now();
    let room = (room.0.clamp(1, MAX_EDGE), room.1.clamp(1, MAX_EDGE));
    let format = image::guess_format(bytes)?;
    let frames = match format {
        ImageFormat::Gif => {
            let mut decoder = GifDecoder::new(Cursor::new(bytes))?;
            decoder.set_limits(Limits::default())?;
            animation(decoder, room)?
        }
        ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(Cursor::new(bytes))?;
            // The WebP decoder ignores `set_limits`, so its canvas is checked against the
            // allocation limit here, before anything is decoded.
            let (width, height) = decoder.dimensions();
            Limits::default().reserve_buffer(width, height, ColorType::Rgba8)?;
            match decoder.has_animation() {
                true => {
                    let _ = decoder.set_background_color(image::Rgba([0, 0, 0, 0]));
                    animation(decoder, room)?
                }
                false => vec![still(decoder, room)?],
            }
        }
        _ => {
            let decoder =
                image::ImageReader::with_format(Cursor::new(bytes), format).into_decoder()?;
            vec![still(decoder, room)?]
        }
    };
    let image = RenderImage::new(frames);
    let held = image.size(0);
    log::debug!(
        "wallpaper: {format:?} of {} bytes held at {}x{} in {} frames for a {}x{} screen, {:?}",
        bytes.len(),
        held.width.0,
        held.height.0,
        image.frame_count(),
        room.0,
        room.1,
        started.elapsed()
    );
    Ok(image)
}

fn still(mut decoder: impl ImageDecoder, room: (u32, u32)) -> Result<Frame, ImageCacheError> {
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    let size = covering((image.width(), image.height()), room);
    let mut image = scaled(premultiplied(image), size);
    bgra(&mut image);
    Ok(Frame::new(image))
}

/// Decodes every frame of an animation at the size that covers `room`, halving all of them
/// each time they outgrow `ANIMATION_BYTES`. A file cut short ends the animation at its last
/// whole frame. It fails when no frame decodes, when a later frame is corrupt, when it has more
/// than `MAX_FRAMES` frames or when its frames cannot be made to fit.
fn animation<'a>(
    decoder: impl AnimationDecoder<'a>,
    room: (u32, u32),
) -> Result<Vec<Frame>, ImageCacheError> {
    let mut frames: Vec<Frame> = Vec::new();
    let mut size = None;
    let mut spent = 0_usize;

    for frame in decoder.into_frames() {
        let frame = match frame {
            Ok(frame) => frame,
            Err(error) if frames.is_empty() || !cut_short(&error) => return Err(error.into()),
            Err(error) => {
                log::debug!("wallpaper: the animation is cut short after its last frame: {error}");
                break;
            }
        };
        if frames.len() == MAX_FRAMES {
            return Err(ImageCacheError::Asset(
                format!("the animation has more than {MAX_FRAMES} frames").into(),
            ));
        }
        let delay = frame.delay();
        let mut buffer = frame.into_buffer();
        premultiply(&mut buffer);
        let image = DynamicImage::ImageRgba8(buffer);
        let (width, height) =
            *size.get_or_insert_with(|| covering((image.width(), image.height()), room));
        let image = scaled(image, (width, height));
        spent = spent.saturating_add(held(&image));
        frames.push(Frame::from_parts(image, 0, 0, delay));

        if spent > ANIMATION_BYTES {
            let half = ((width / 2).max(1), (height / 2).max(1));
            if half == (width, height) {
                return Err(ImageCacheError::Asset(
                    "the animation has more frames than a background may hold".into(),
                ));
            }
            for frame in &mut frames {
                let small = imageops::thumbnail(frame.buffer(), half.0, half.1);
                *frame = Frame::from_parts(small, 0, 0, frame.delay());
            }
            spent = frames.iter().map(|frame| held(frame.buffer())).sum();
            size = Some(half);
        }
    }
    if frames.is_empty() {
        return Err(ImageCacheError::Asset(
            "the animation holds no frame that decodes".into(),
        ));
    }
    for frame in &mut frames {
        bgra(frame.buffer_mut());
    }
    Ok(frames)
}

/// Whether a frame failed to decode only because the file ends before it, which keeps the frames
/// before it. Any other failure means the data itself is corrupt.
fn cut_short(error: &ImageError) -> bool {
    match error {
        ImageError::IoError(error) => error.kind() == ErrorKind::UnexpectedEof,
        ImageError::Decoding(error) => error
            .source()
            .and_then(|source| source.downcast_ref::<gif::DecodingError>())
            .is_some_and(|error| matches!(error, gif::DecodingError::UnexpectedEof)),
        _ => false,
    }
}

/// The memory a decoded frame of `image` takes while it is held.
fn held(image: &RgbaImage) -> usize {
    image.as_raw().len().saturating_add(FRAME_OVERHEAD)
}

/// `image` with its colour premultiplied by alpha when it has an alpha channel. This has to
/// happen before any scaling, or the colour of transparent pixels bleeds into the visible edges.
fn premultiplied(image: DynamicImage) -> DynamicImage {
    if !image.color().has_alpha() {
        return image;
    }
    let mut image = image.into_rgba8();
    premultiply(&mut image);
    DynamicImage::ImageRgba8(image)
}

/// Scales each pixel's colour by its own alpha, which is how the renderer expects a translucent
/// image. Left as decoded, a pixel that is only a little transparent draws brighter than the
/// ones around it and shows as a speck.
fn premultiply(image: &mut RgbaImage) {
    for pixel in image.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        if alpha == 255 {
            continue;
        }
        for channel in &mut pixel[..3] {
            *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
        }
    }
}

/// The size an image of `size` is held at to cover `room`: scaled down, keeping its aspect,
/// until one side meets the room's and the other still reaches past it. An image that is
/// already no larger keeps its size. A side that would still be longer than `MAX_EDGE`, as a
/// panorama's is, brings the whole image down to it, since no texture may be larger.
fn covering(size: (u32, u32), room: (u32, u32)) -> (u32, u32) {
    let (width, height) = (size.0.max(1) as f32, size.1.max(1) as f32);
    let cover = (room.0 as f32 / width).max(room.1 as f32 / height);
    let fit = MAX_EDGE as f32 / width.max(height);
    let scale = cover.min(fit);
    match scale < 1. {
        true => (
            ((width * scale).round() as u32).max(1),
            ((height * scale).round() as u32).max(1),
        ),
        false => (size.0.max(1), size.1.max(1)),
    }
}

/// `image` as RGBA at exactly `size`. More than halving an image goes through the cheaper
/// box filter, which is also the one that does not alias at that ratio.
fn scaled(image: DynamicImage, size: (u32, u32)) -> RgbaImage {
    let image = match (image.width(), image.height()) {
        held if held == size => image,
        (width, _) if width > size.0.saturating_mul(2) => image.thumbnail_exact(size.0, size.1),
        _ => image.resize_exact(size.0, size.1, imageops::FilterType::Triangle),
    };
    image.into_rgba8()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};

    use super::wallpaper;

    /// A 1x1 GIF of one frame.
    const GIF: &str = "47494638396101000100800000000000ffffff2c00000000010001000002024401003b";

    fn gif(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
            .collect()
    }

    /// A 1x1 GIF of `frames` frames, each one pixel in the same colour.
    fn frames(frames: usize) -> Vec<u8> {
        let (header, frame, trailer) = (&GIF[..38], &GIF[38..68], &GIF[68..]);
        gif(&format!("{header}{}{trailer}", frame.repeat(frames)))
    }

    #[test]
    fn animation_without_its_trailer_keeps_the_frames_before_it() {
        let image = wallpaper(&gif(&GIF[..GIF.len() - 2]), (1, 1)).unwrap();
        assert_eq!(image.frame_count(), 1);
        // Cut off partway through the descriptor of a second frame.
        let image = wallpaper(&gif(&format!("{}{}", &GIF[..68], &GIF[38..50])), (1, 1)).unwrap();
        assert_eq!(image.frame_count(), 1);
    }

    #[test]
    fn animation_with_a_corrupt_later_frame_is_refused() {
        // A block of an unknown kind where the second frame or the trailer belongs.
        let corrupt = format!("{}99{}", &GIF[..68], &GIF[38..]);
        assert!(wallpaper(&gif(&corrupt), (1, 1)).is_err());
    }

    #[test]
    fn animation_of_many_tiny_frames_is_refused_past_the_frame_limit() {
        assert_eq!(wallpaper(&frames(3), (1, 1)).unwrap().frame_count(), 3);
        assert_eq!(
            wallpaper(&frames(super::MAX_FRAMES), (1, 1))
                .unwrap()
                .frame_count(),
            super::MAX_FRAMES
        );
        let error = wallpaper(&frames(super::MAX_FRAMES + 1), (1, 1))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("frames"), "{error}");
    }

    #[test]
    fn tiny_frames_are_charged_for_more_than_their_pixels() {
        let pixel = RgbaImage::new(1, 1);
        assert!(super::held(&pixel) > pixel.as_raw().len());
        assert!(super::MAX_FRAMES * super::held(&pixel) < super::ANIMATION_BYTES);
    }

    #[test]
    fn bytes_that_are_no_image_or_a_broken_one_are_refused() {
        assert!(wallpaper(b"not an image at all", (1, 1)).is_err());
        assert!(wallpaper(b"\x89PNG\r\n\x1a\nthe rest is missing", (1, 1)).is_err());
        assert!(wallpaper(&[], (1, 1)).is_err());
    }

    #[test]
    fn animation_with_a_huge_logical_screen_is_refused_before_allocating_it() {
        let huge = format!("{}ffffffff{}", &GIF[..12], &GIF[20..]);
        assert!(wallpaper(&gif(&huge), (1, 1)).is_err());
    }

    #[test]
    fn webp_with_a_huge_canvas_is_refused_before_allocating_it() {
        // An animated WebP whose canvas is 65535x65535 and whose one frame holds nothing.
        let mut webp = b"RIFF\x44\0\0\0WEBPVP8X\x0a\0\0\0\x02\0\0\0".to_vec();
        webp.extend_from_slice(&[0xfe, 0xff, 0x00, 0xfe, 0xff, 0x00]);
        webp.extend_from_slice(b"ANIM\x06\0\0\0\0\0\0\0\0\0");
        webp.extend_from_slice(b"ANMF\x18\0\0\0");
        webp.extend_from_slice(&[0; 16]);
        webp.extend_from_slice(b"VP8L\0\0\0\0");
        let error = wallpaper(&webp, (1, 1)).err().unwrap().to_string();
        assert!(error.to_lowercase().contains("limit"), "{error}");
    }

    #[test]
    fn transparent_pixels_do_not_darken_the_visible_ones_when_scaled() {
        let mut picture = RgbaImage::new(4, 2);
        for (x, _, pixel) in picture.enumerate_pixels_mut() {
            *pixel = match x % 2 {
                0 => Rgba([255, 255, 255, 255]),
                _ => Rgba([0, 0, 0, 0]),
            };
        }
        let mut png = Vec::new();
        DynamicImage::ImageRgba8(picture)
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();

        let image = wallpaper(&png, (2, 1)).unwrap();
        for pixel in image.as_bytes(0).unwrap().as_chunks::<4>().0 {
            assert_eq!(
                pixel[..3],
                [pixel[3]; 3],
                "white premultiplied is its own alpha"
            );
        }
    }
}
