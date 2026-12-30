//! Turns a chosen file into a profile picture: the square middle in a fixed size,
//! encoded again so that no metadata of the file is left.
#![forbid(unsafe_code)]

use crate::codec::{frames, still_image};
use damson_preview::{Kind, MAX_PORTRAIT, MAX_PORTRAIT_PIXELS, PORTRAIT_SIDE};
use image::{
    Delay, DynamicImage, ExtendedColorType, Frame, ImageEncoder, RgbaImage,
    codecs::{
        gif::{GifEncoder, Repeat},
        png::PngEncoder,
    },
    imageops::FilterType,
};

/// Sides of a moving picture, tried in order until the result is small enough.
const MOVING_SIDES: [u32; 3] = [128, 96, 64];
/// Between the best colors and the fastest encoding, which are 1 and 30.
const GIF_SPEED: i32 = 10;

fn square(image: &DynamicImage, most: u32) -> RgbaImage {
    let side = image.width().min(image.height());
    let (x, y) = ((image.width() - side) / 2, (image.height() - side) / 2);
    let middle = image.crop_imm(x, y, side, side);
    if side <= most {
        return middle.into_rgba8();
    }
    middle
        .resize_exact(most, most, FilterType::Triangle)
        .into_rgba8()
}

fn png(image: &RgbaImage) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (width, height) = image.dimensions();
    PngEncoder::new(&mut out)
        .write_image(image, width, height, ExtendedColorType::Rgba8)
        .ok()?;
    Some(out)
}

fn gif(frames: &[(u32, DynamicImage)], side: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = GifEncoder::new_with_speed(&mut out, GIF_SPEED);
    encoder.set_repeat(Repeat::Infinite).ok()?;
    for (delay_ms, image) in frames {
        let delay = Delay::from_numer_denom_ms(*delay_ms, 1);
        let frame = Frame::from_parts(square(image, side), 0, 0, delay);
        encoder.encode_frame(frame).ok()?;
    }
    drop(encoder);
    Some(out)
}

pub(super) fn make(data: &[u8]) -> Option<(Kind, Vec<u8>)> {
    let kind = if data.starts_with(b"\x89PNG") {
        Kind::Png
    } else if data.starts_with(b"GIF8") {
        Kind::Gif
    } else {
        Kind::Jpeg
    };
    let still = |image: &DynamicImage| Some((Kind::Png, png(&square(image, PORTRAIT_SIDE))?));
    let result = if kind == Kind::Gif {
        // Each frame shrinks at once. The full size of all of them has no limit here.
        let largest = MOVING_SIDES[0];
        let moving = frames(data, |image| {
            DynamicImage::ImageRgba8(square(&image, largest))
        })?;
        if moving.len() == 1 {
            still(&moving[0].1)
        } else {
            let pixels = |side: u32| moving.len() * (side * side * 4) as usize;
            let sizes = MOVING_SIDES.into_iter();
            let sizes = sizes.filter(|side| pixels(*side) <= MAX_PORTRAIT_PIXELS);
            let mut tries = sizes.filter_map(|side| gif(&moving, side));
            tries
                .find(|bytes| bytes.len() <= MAX_PORTRAIT)
                .map(|bytes| (Kind::Gif, bytes))
        }
    } else {
        still(&still_image(kind, data)?)
    };
    result.filter(|(_, bytes)| bytes.len() <= MAX_PORTRAIT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::decode;
    use damson_preview::portrait_kind;
    use image::{Rgba, codecs::jpeg::JpegEncoder};

    /// Red on the left, green in the middle, blue on the right.
    fn stripes(width: u32, height: u32) -> RgbaImage {
        RgbaImage::from_fn(width, height, |x, _| {
            Rgba(match x * 3 / width {
                0 => [255, 0, 0, 255],
                1 => [0, 255, 0, 255],
                _ => [0, 0, 255, 255],
            })
        })
    }

    fn animated(count: u32, width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = GifEncoder::new_with_speed(&mut out, 30);
        for i in 0..count {
            let image = RgbaImage::from_fn(width, height, |x, y| {
                let value = x.wrapping_mul(31).wrapping_add(y.wrapping_mul(17)) ^ (i * 40);
                Rgba([value as u8, (value >> 1) as u8, (i * 50) as u8, 255])
            });
            let delay = Delay::from_numer_denom_ms(50, 1);
            encoder
                .encode_frame(Frame::from_parts(image, 0, 0, delay))
                .unwrap();
        }
        drop(encoder);
        out
    }

    #[test]
    fn the_middle_square_is_kept_in_a_fixed_size() {
        for (width, height) in [(900, 300), (30, 10), (300, 900), (1, 1)] {
            let (kind, bytes) = make(&png(&stripes(width, height)).unwrap()).unwrap();
            let picture = decode(kind, &bytes).unwrap();
            let side = width.min(height).min(PORTRAIT_SIDE);
            assert!(kind == Kind::Png && (picture.width, picture.height) == (side, side));
            assert!(portrait_kind(&bytes) == Some(kind));
            if width > height {
                let rgba = &picture.frames[0].rgba;
                assert!(rgba.as_chunks().0.iter().all(|p| *p == [0, 255, 0, 255]));
            }
        }
    }

    #[test]
    fn nothing_of_the_file_but_its_pixels_is_left() {
        let image = DynamicImage::ImageRgba8(stripes(90, 90)).into_rgb8();
        let mut jpeg = Vec::new();
        JpegEncoder::new(&mut jpeg).encode_image(&image).unwrap();
        // A comment segment behind the start marker, as a camera would add one.
        let note = b"51.5007 N, 0.1246 W";
        let mut tagged = jpeg[..2].to_vec();
        tagged.extend_from_slice(&[0xff, 0xfe, 0, note.len() as u8 + 2]);
        tagged.extend_from_slice(note);
        tagged.extend_from_slice(&jpeg[2..]);
        let (kind, bytes) = make(&tagged).unwrap();
        assert!(kind == Kind::Png && decode(kind, &bytes).is_some());
        assert!(!bytes.windows(note.len()).any(|part| part == note));
        assert_eq!(make(&jpeg).unwrap().1, bytes, "the same picture without it");
    }

    #[test]
    fn a_moving_picture_keeps_its_frames_and_a_single_one_is_still() {
        let (kind, bytes) = make(&animated(5, 200, 100)).unwrap();
        let picture = decode(kind, &bytes).unwrap();
        assert!(kind == Kind::Gif && portrait_kind(&bytes) == Some(kind));
        assert_eq!((picture.width, picture.height), (100, 100));
        let delays: Vec<_> = picture.frames.iter().map(|f| f.delay_ms).collect();
        assert_eq!(delays, [50; 5]);
        assert!(picture.frames.windows(2).all(|f| f[0].rgba != f[1].rgba));
        let (kind, _) = make(&animated(1, 40, 40)).unwrap();
        assert!(kind == Kind::Png);
    }

    #[test]
    fn other_or_damaged_files_give_nothing() {
        let mut cut = png(&stripes(30, 30)).unwrap();
        cut.truncate(cut.len() - 5);
        for data in [&b""[..], b"GIF89a;", b"%PDF-1.7", b"\xff\xd8\xff\xd9", &cut] {
            assert!(make(data).is_none());
        }
        assert!(make(&animated(121, 2, 2)).is_none(), "too many frames");
    }
}
