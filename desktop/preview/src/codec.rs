//! Bounded decoding for the preview helper.
#![forbid(unsafe_code)]

use damson_preview::{self as wire, Frame, Kind, Picture};
use image::{
    AnimationDecoder, DynamicImage, ImageDecoder, Limits,
    codecs::{gif::GifDecoder, jpeg::JpegDecoder, png::PngDecoder},
};
use std::io::{self, Cursor};
use std::process::ExitCode;

const MAX_SIDE: u32 = 8192;
const MAX_PIXELS: u64 = 16_000_000;
const MAX_DECODE_BYTES: u64 = 96 * 1024 * 1024;
const MAX_GIF_PIXELS: u64 = 64_000_000;
// All 120 frames at this size fit in the reply budget.
const GIF_WIDTH: u32 = 320;
const GIF_HEIGHT: u32 = 208;

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    limits
}

fn checked_dimensions(decoder: &mut impl ImageDecoder) -> Option<(u32, u32)> {
    let (w, h) = decoder.dimensions();
    let mut budget = limits();
    budget.check_dimensions(w, h).ok()?;
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return None;
    }
    budget.reserve(decoder.total_bytes()).ok()?;
    decoder.set_limits(budget).ok()?;
    Some((w, h))
}

fn reduce(image: DynamicImage, width: u32, height: u32) -> image::RgbaImage {
    if image.width() <= width && image.height() <= height {
        image.into_rgba8()
    } else {
        image.thumbnail(width, height).into_rgba8()
    }
}

fn upright(mut decoder: impl ImageDecoder) -> Option<DynamicImage> {
    checked_dimensions(&mut decoder)?;
    let orientation = decoder.orientation().ok()?;
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    Some(image)
}

fn still(image: DynamicImage) -> Option<Picture> {
    let scaled = reduce(image, wire::MAX_WIDTH, wire::MAX_HEIGHT);
    let (width, height) = scaled.dimensions();
    Some(Picture {
        width,
        height,
        frames: vec![Frame {
            delay_ms: 0,
            rgba: scaled.into_raw(),
        }],
    })
}

/// Every frame with its delay. `scale` sees one complete frame at a time.
pub(super) fn frames<T>(data: &[u8], scale: impl Fn(DynamicImage) -> T) -> Option<Vec<(u32, T)>> {
    if !(data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) || data.last() != Some(&0x3b) {
        return None;
    }
    let mut decoder = GifDecoder::new(Cursor::new(data)).ok()?;
    let (w, h) = checked_dimensions(&mut decoder)?;
    let pixels = u64::from(w) * u64::from(h);
    let mut time = 0u32;
    let mut frames = Vec::new();
    for item in decoder.into_frames() {
        let frame = item.ok()?;
        if frames.len() >= wire::MAX_FRAMES
            || pixels * (frames.len() as u64 + 1) > MAX_GIF_PIXELS
            || frame.buffer().dimensions() != (w, h)
            || frame.left() != 0
            || frame.top() != 0
        {
            return None;
        }
        let (num, den) = frame.delay().numer_denom_ms();
        let delay = num.checked_div(den)?;
        let delay_ms = if delay == 0 {
            100
        } else {
            delay.clamp(wire::MIN_DELAY_MS, wire::MAX_DELAY_MS)
        };
        time = time.checked_add(delay_ms)?;
        if time > wire::MAX_DURATION_MS {
            return None;
        }
        let image = DynamicImage::ImageRgba8(frame.into_buffer());
        frames.push((delay_ms, scale(image)));
    }
    (!frames.is_empty()).then_some(frames)
}

fn animation(data: &[u8]) -> Option<Picture> {
    let mut size = None;
    let mut all = Vec::new();
    for (delay_ms, scaled) in frames(data, |image| reduce(image, GIF_WIDTH, GIF_HEIGHT))? {
        let dimensions = scaled.dimensions();
        if *size.get_or_insert(dimensions) != dimensions {
            return None;
        }
        all.push(Frame {
            delay_ms,
            rgba: scaled.into_raw(),
        });
    }
    let (width, height) = size?;
    Some(Picture {
        width,
        height,
        frames: all,
    })
}

pub(super) fn still_image(kind: Kind, data: &[u8]) -> Option<DynamicImage> {
    // Never dispatch to a decoder selected only by the file name. Require
    // the end marker as well, since some decoders tolerate a truncated file.
    match kind {
        Kind::Png
            if data.starts_with(b"\x89PNG\r\n\x1a\n")
                && data.ends_with(b"\0\0\0\0IEND\xaeB\x60\x82") =>
        {
            let decoder = PngDecoder::with_limits(Cursor::new(data), limits()).ok()?;
            if decoder.is_apng().ok()? {
                return None;
            }
            upright(decoder)
        }
        Kind::Jpeg | Kind::Screen
            if data.starts_with(&[0xff, 0xd8, 0xff]) && data.ends_with(&[0xff, 0xd9]) =>
        {
            let decoder = JpegDecoder::new(Cursor::new(data)).ok()?;
            if kind == Kind::Screen {
                let (w, h) = decoder.dimensions();
                if w > wire::MAX_WIDTH || h > wire::MAX_HEIGHT {
                    return None;
                }
            }
            upright(decoder)
        }
        _ => None,
    }
}

pub(super) fn decode(kind: Kind, data: &[u8]) -> Option<Picture> {
    match kind {
        Kind::Gif => animation(data),
        _ => still(still_image(kind, data)?),
    }
}

pub(super) fn run(input: impl io::Read, output: impl io::Write) -> ExitCode {
    let Ok((kind, data)) = wire::read_request(input) else {
        return ExitCode::FAILURE;
    };
    if kind == Kind::Portrait {
        let made = crate::portrait::make(&data);
        return match made.map(|(kind, bytes)| wire::write_portrait(output, kind, &bytes)) {
            Some(Ok(())) => ExitCode::SUCCESS,
            _ => ExitCode::FAILURE,
        };
    }
    let Some(picture) = decode(kind, &data) else {
        return ExitCode::FAILURE;
    };
    if picture.write(output, kind).is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
