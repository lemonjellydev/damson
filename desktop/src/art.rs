//! Pictures, made for the exact number of screen pixels so nothing is blurred.

use image::{ImageFormat, RgbaImage, imageops};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// The logo reduced to `size` screen pixels, from the largest picture in the icon file.
pub fn logo(size: u32) -> Image {
    let icon = include_bytes!("../logo/damson.ico");
    shown(icon, ImageFormat::Ico, size)
}

/// A person with a plus, for adding a friend.
pub fn person(size: u32) -> Image {
    let person = include_bytes!("../art/person.png");
    shown(person, ImageFormat::Png, size)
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

/// Reduces with the colours weighted by their opacity, so cut-out edges get no dark rim.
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
