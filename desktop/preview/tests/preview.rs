#![forbid(unsafe_code)]
use damson_preview::{self as wire, Kind, Picture};
use image::{Delay, DynamicImage, Frame, ImageFormat, Rgba, RgbaImage, codecs::gif::GifEncoder};
use std::io::{Cursor, Write};
use std::process::{Command, Stdio};

fn preview(kind: Kind, data: &[u8]) -> Option<Picture> {
    let mut helper = Command::new(env!("CARGO_BIN_EXE_damson-preview"))
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = helper.stdin.take().unwrap();
    wire::request(&mut input, kind, data).unwrap();
    input.flush().unwrap();
    drop(input);
    let picture = Picture::read(helper.stdout.take().unwrap(), kind);
    if !helper.wait().unwrap().success() {
        assert!(picture.is_err());
        return None;
    }
    Some(picture.unwrap())
}

fn still(format: ImageFormat, w: u32, h: u32) -> Vec<u8> {
    let surface = RgbaImage::from_pixel(w, h, Rgba([80, 130, 220, 255]));
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(surface)
        .write_to(&mut out, format)
        .unwrap();
    out.into_inner()
}

fn animated(count: usize, ms: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut writer = GifEncoder::new(&mut bytes);
        for i in 0..count {
            let rgba = if i % 2 == 0 {
                [255, 0, 0, 255]
            } else {
                [0, 255, 0, 255]
            };
            let buffer = RgbaImage::from_pixel(8, 4, Rgba(rgba));
            writer
                .encode_frame(Frame::from_parts(
                    buffer,
                    0,
                    0,
                    Delay::from_numer_denom_ms(ms, 1),
                ))
                .unwrap();
        }
    }
    bytes
}

#[test]
fn png_and_jpeg_scale_without_distorting_the_aspect_ratio() {
    for (kind, format) in [
        (Kind::Png, ImageFormat::Png),
        (Kind::Jpeg, ImageFormat::Jpeg),
    ] {
        let data = still(format, 960, 480);
        let picture = preview(kind, &data).unwrap();
        assert_eq!((picture.width, picture.height), (640, 320));
        assert_eq!(picture.frames.len(), 1);
        let first = &picture.frames[0].rgba;
        assert!(
            first[0].abs_diff(80) <= 3
                && first[1].abs_diff(130) <= 3
                && first[2].abs_diff(220) <= 3
        );
        assert_eq!(first[3], 255);
        assert!(preview(kind, &data[..data.len() - 1]).is_none());
        assert!(preview(Kind::Gif, &data).is_none());
    }
}

#[test]
fn screen_frames_must_already_fit_the_viewer() {
    let source = still(ImageFormat::Jpeg, 640, 360);
    let frame = preview(Kind::Screen, &source).unwrap();
    assert_eq!((frame.width, frame.height), (640, 360));
    assert!(preview(Kind::Screen, &still(ImageFormat::Jpeg, 641, 360)).is_none());
    assert!(preview(Kind::Screen, &still(ImageFormat::Png, 640, 360)).is_none());
}

#[test]
fn gif_frames_retain_order_color_and_timing() {
    let data = animated(2, 70);
    let picture = preview(Kind::Gif, &data).unwrap();
    assert_eq!((picture.width, picture.height), (8, 4));
    assert_eq!(picture.frames.len(), 2);
    assert_eq!(&picture.frames[0].rgba[..4], &[255, 0, 0, 255]);
    assert_eq!(&picture.frames[1].rgba[..4], &[0, 255, 0, 255]);
    assert_eq!(picture.frames[1].delay_ms, 70);
    assert!(preview(Kind::Png, &data).is_none());
    assert!(preview(Kind::Gif, &data[..data.len() - 1]).is_none());
}

#[test]
fn reject_images_outside_the_dimension_frame_and_duration_budgets() {
    assert!(preview(Kind::Png, &still(ImageFormat::Png, 8193, 1)).is_none());
    assert!(preview(Kind::Gif, &animated(wire::MAX_FRAMES + 1, 20)).is_none());
    assert!(preview(Kind::Gif, &animated(7, 5000)).is_none());
}

#[test]
fn reject_damaged_contents_despite_the_expected_signature() {
    for (kind, bytes) in [
        (
            Kind::Png,
            &b"\x89PNG\r\n\x1a\n\0\0\0\0IEND\xaeB\x60\x82"[..],
        ),
        (Kind::Jpeg, &[0xff, 0xd8, 0xff, 0xd9]),
        (Kind::Gif, b"GIF89a;"),
    ] {
        assert!(preview(kind, bytes).is_none());
    }
}
