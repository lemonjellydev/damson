//! Rasterizes desktop icons at the target physical size to avoid scaling artifacts.

use crate::faces::Cut;
use image::{ImageFormat, RgbaImage, imageops};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Resample the largest icon entry to `size` physical pixels.
pub fn logo(size: u32) -> Image {
    let icon = include_bytes!("../logo/damson.ico");
    shown(icon, ImageFormat::Ico, size)
}

pub fn person(size: u32) -> Image {
    let person = include_bytes!("../art/person.png");
    shown(person, ImageFormat::Png, size)
}

/// One of the bundled smileys.
pub fn smiley(file: &[u8], size: u32) -> Image {
    shown(file, ImageFormat::Png, size)
}

fn shown(file: &[u8], format: ImageFormat, size: u32) -> Image {
    pixels(file, format, size).map_or_else(Image::default, |image| to_slint(&image))
}

fn pixels(file: &[u8], format: ImageFormat, size: u32) -> Option<RgbaImage> {
    if !(1..=4096).contains(&size) {
        return None;
    }
    let source = image::load_from_memory_with_format(file, format).ok()?;
    Some(reduce(source.into_rgba8(), size))
}

/// A square profile picture with rounded corners.
pub fn face(rgba: &[u8], width: u32, height: u32, cut: Cut) -> Image {
    portrait(rgba, width, height, cut).map_or_else(Image::default, |image| to_slint(&image))
}

/// The same as plain pixels, for the system.
pub fn portrait(rgba: &[u8], width: u32, height: u32, cut: Cut) -> Option<RgbaImage> {
    let source = RgbaImage::from_raw(width, height, rgba.to_vec());
    let source = source.filter(|_| (1..=4096).contains(&cut.size))?;
    let mut image = if source.dimensions() == (cut.size, cut.size) {
        source
    } else {
        reduce(source, cut.size)
    };
    if cut.gray {
        for p in image.pixels_mut() {
            let [r, g, b, _] = p.0.map(u32::from);
            p.0[..3].fill(((r * 299 + g * 587 + b * 114 + 500) / 1000) as u8);
        }
    }
    round_corners(&mut image, cut.radius.min(cut.size / 2));
    Some(image)
}

/// The renderer clips only to rectangles, so the corners are part of the image.
fn round_corners(image: &mut RgbaImage, radius: u32) {
    let (size, edge) = (image.width(), radius as f32);
    for (x, y) in (0..radius).flat_map(|y| (0..radius).map(move |x| (x, y))) {
        let away = |at: u32| edge - at as f32 - 0.5;
        let cover = (edge - away(x).hypot(away(y)) + 0.5).clamp(0.0, 1.0);
        for (x, y) in [
            (x, y),
            (size - 1 - x, y),
            (x, size - 1 - y),
            (size - 1 - x, size - 1 - y),
        ] {
            let alpha = &mut image.get_pixel_mut(x, y).0[3];
            *alpha = (f32::from(*alpha) * cover).round() as u8;
        }
    }
}

/// Weight color channels by alpha to avoid dark fringes along transparent edges.
fn reduce(mut source: RgbaImage, size: u32) -> RgbaImage {
    for p in source.pixels_mut() {
        let a = u16::from(p.0[3]);
        for c in &mut p.0[..3] {
            *c = ((u16::from(*c) * a + 127) / 255) as u8;
        }
    }
    let mut small = imageops::resize(&source, size, size, imageops::FilterType::CatmullRom);
    for p in small.pixels_mut() {
        let a = u16::from(p.0[3]);
        for c in &mut p.0[..3] {
            let plain = (u16::from(*c) * 255 + a / 2).checked_div(a);
            *c = plain.unwrap_or(0).min(255) as u8;
        }
    }
    small
}

fn to_slint(image: &RgbaImage) -> Image {
    let pixels = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        image.as_raw(),
        image.width(),
        image.height(),
    );
    Image::from_rgba8(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOGO: &[u8] = include_bytes!("../logo/damson.ico");

    fn logo_pixels(size: u32) -> Option<RgbaImage> {
        pixels(LOGO, ImageFormat::Ico, size)
    }

    #[test]
    fn the_logo_exists_in_every_size() {
        for size in 1..=100 {
            let logo = logo_pixels(size).unwrap();
            assert_eq!(logo.dimensions(), (size, size));
        }
        assert!(logo_pixels(0).is_none());
        assert!(logo_pixels(5000).is_none());
        let largest = image::load_from_memory_with_format(LOGO, ImageFormat::Ico);
        assert_eq!(largest.unwrap().width(), 256);
    }

    #[test]
    fn the_logo_is_upright_and_in_its_own_colours() {
        for size in [16, 18, 32, 64, 96] {
            let logo = logo_pixels(size).unwrap();
            let at = |x: u32, y: u32| logo.get_pixel(x * size / 16, y * size / 16).0;
            let [r, g, b, a] = at(5, 9);
            assert!(r > g && b > g && a == 255, "fruit at {size}");
            let [r, g, b, a] = at(12, 6);
            assert!(g > r && r > b && a == 255, "leaf at {size}");
            assert_eq!([at(1, 1)[3], at(0, 15)[3]], [0, 0], "corners at {size}");
        }
    }

    #[test]
    fn the_symbol_for_adding_a_friend_fits_the_asked_size() {
        for size in [22, 28, 33, 44] {
            let drawn = person(size).size();
            assert_eq!((drawn.width, drawn.height), (size, size));
        }
    }
}
