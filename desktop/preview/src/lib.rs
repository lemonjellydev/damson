//! Byte protocol for one preview per channel. No file names or metadata.
#![forbid(unsafe_code)]

use std::io::{self, ErrorKind, Read, Write};

pub mod playing;
mod shape;
pub use shape::portrait_kind;

pub const MAX_INPUT: usize = 12 * 1024 * 1024;
pub const MAX_WIDTH: u32 = 640;
pub const MAX_HEIGHT: u32 = 480;
pub const MAX_FRAMES: usize = 120;
pub const MAX_DURATION_MS: u32 = 30_000;
pub const MIN_DELAY_MS: u32 = 20;
pub const MAX_DELAY_MS: u32 = 5_000;
pub const MAX_OUTPUT: usize = 32 * 1024 * 1024;
const REQUEST: [u8; 4] = *b"DMR1";
const REPLY: [u8; 4] = *b"DMP1";
/// Longest side of a profile picture.
pub const PORTRAIT_SIDE: u32 = 256;
/// Encoded profile picture.
pub const MAX_PORTRAIT: usize = 1024 * 1024;
/// Decoded frames of an animated profile picture, which stay in memory.
pub const MAX_PORTRAIT_PIXELS: usize = 4 * 1024 * 1024;
const PORTRAIT_REPLY: [u8; 4] = *b"DMA1";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Kind {
    Png = 1,
    Jpeg = 2,
    Gif = 3,
    Screen = 4,
    /// PNG, JPEG or GIF of any shape. The reply is a new file, see [`read_portrait`].
    Portrait = 5,
}

fn invalid() -> io::Error {
    ErrorKind::InvalidData.into()
}

fn bytes<const N: usize>(source: &mut impl Read) -> io::Result<[u8; N]> {
    let mut buffer = [0; N];
    source.read_exact(&mut buffer)?;
    Ok(buffer)
}

fn end(source: &mut impl Read) -> io::Result<()> {
    match source.read(&mut [0])? {
        0 => Ok(()),
        _ => Err(invalid()),
    }
}

fn input_len(len: usize) -> io::Result<()> {
    if (1..=MAX_INPUT).contains(&len) {
        Ok(())
    } else {
        Err(invalid())
    }
}

pub fn request(mut out: impl Write, kind: Kind, data: &[u8]) -> io::Result<()> {
    input_len(data.len())?;
    out.write_all(&REQUEST)?;
    out.write_all(&[kind as u8])?;
    out.write_all(&(data.len() as u32).to_be_bytes())?;
    out.write_all(data)?;
    out.flush()
}

pub fn read_request(mut source: impl Read) -> io::Result<(Kind, Vec<u8>)> {
    if bytes::<4>(&mut source)? != REQUEST {
        return Err(invalid());
    }
    let kind = match bytes::<1>(&mut source)?[0] {
        1 => Kind::Png,
        2 => Kind::Jpeg,
        3 => Kind::Gif,
        4 => Kind::Screen,
        5 => Kind::Portrait,
        _ => return Err(invalid()),
    };
    let len = u32::from_be_bytes(bytes(&mut source)?) as usize;
    input_len(len)?;
    let mut data = vec![0; len];
    source.read_exact(&mut data)?;
    end(&mut source)?;
    Ok((kind, data))
}

pub fn write_portrait(mut out: impl Write, kind: Kind, data: &[u8]) -> io::Result<()> {
    if !matches!(kind, Kind::Png | Kind::Gif) || !(1..=MAX_PORTRAIT).contains(&data.len()) {
        return Err(invalid());
    }
    out.write_all(&PORTRAIT_REPLY)?;
    out.write_all(&[kind as u8])?;
    out.write_all(&(data.len() as u32).to_be_bytes())?;
    out.write_all(data)?;
    out.flush()
}

/// An encoded PNG or GIF. Check it like one from a friend before it is used.
pub fn read_portrait(mut source: impl Read) -> io::Result<Vec<u8>> {
    if bytes::<4>(&mut source)? != PORTRAIT_REPLY || !matches!(bytes::<1>(&mut source)?, [1 | 3]) {
        return Err(invalid());
    }
    let len = u32::from_be_bytes(bytes(&mut source)?) as usize;
    if !(1..=MAX_PORTRAIT).contains(&len) {
        return Err(invalid());
    }
    let mut data = vec![0; len];
    source.read_exact(&mut data)?;
    end(&mut source)?;
    Ok(data)
}

#[derive(Clone, Eq, PartialEq)]
pub struct Frame {
    pub delay_ms: u32,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Eq, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<Frame>,
}

fn frame_size(kind: Kind, width: u32, height: u32, count: usize) -> io::Result<usize> {
    if !(1..=MAX_WIDTH).contains(&width)
        || !(1..=MAX_HEIGHT).contains(&height)
        || !(1..=MAX_FRAMES).contains(&count)
        || (kind != Kind::Gif && count != 1)
    {
        return Err(invalid());
    }
    let size = (width * height * 4) as usize;
    if size > MAX_OUTPUT / count {
        return Err(invalid());
    }
    Ok(size)
}

fn elapsed(kind: Kind, total: u32, delay: u32) -> io::Result<u32> {
    if kind == Kind::Gif {
        if !(MIN_DELAY_MS..=MAX_DELAY_MS).contains(&delay) {
            return Err(invalid());
        }
    } else if delay != 0 {
        return Err(invalid());
    }
    total
        .checked_add(delay)
        .filter(|v| *v <= MAX_DURATION_MS)
        .ok_or_else(invalid)
}

impl Picture {
    pub fn write(&self, mut out: impl Write, kind: Kind) -> io::Result<()> {
        let size = frame_size(kind, self.width, self.height, self.frames.len())?;
        let mut total = 0;
        for frame in &self.frames {
            if frame.rgba.len() != size {
                return Err(invalid());
            }
            total = elapsed(kind, total, frame.delay_ms)?;
        }
        out.write_all(&REPLY)?;
        out.write_all(&[kind as u8])?;
        out.write_all(&self.width.to_be_bytes())?;
        out.write_all(&self.height.to_be_bytes())?;
        out.write_all(&[self.frames.len() as u8])?;
        for frame in &self.frames {
            out.write_all(&frame.delay_ms.to_be_bytes())?;
            out.write_all(&frame.rgba)?;
        }
        out.flush()
    }

    /// Check the entire reply, including EOF, before exposing any frames.
    pub fn read(mut source: impl Read, expected: Kind) -> io::Result<Self> {
        if bytes::<4>(&mut source)? != REPLY || bytes::<1>(&mut source)? != [expected as u8] {
            return Err(invalid());
        }
        let width = u32::from_be_bytes(bytes(&mut source)?);
        let height = u32::from_be_bytes(bytes(&mut source)?);
        let count = bytes::<1>(&mut source)?[0] as usize;
        let size = frame_size(expected, width, height, count)?;
        let mut frames = Vec::with_capacity(count);
        let mut total = 0;
        for _ in 0..count {
            let delay_ms = u32::from_be_bytes(bytes(&mut source)?);
            total = elapsed(expected, total, delay_ms)?;
            let mut rgba = vec![0; size];
            source.read_exact(&mut rgba)?;
            frames.push(Frame { delay_ms, rgba });
        }
        end(&mut source)?;
        Ok(Self {
            width,
            height,
            frames,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_enforce_size_format_and_end_of_input() {
        let mut buf = vec![];
        request(&mut buf, Kind::Jpeg, &[1, 2, 3]).unwrap();
        assert_eq!(
            read_request(buf.as_slice()).unwrap(),
            (Kind::Jpeg, vec![1, 2, 3])
        );
        for n in 0..buf.len() {
            assert!(read_request(&buf[..n]).is_err());
        }
        let mut wrong = buf.clone();
        for value in (0..=u8::MAX).filter(|v| !(1..=5).contains(v)) {
            wrong[4] = value;
            assert!(read_request(wrong.as_slice()).is_err());
        }
        buf.push(4);
        assert!(read_request(buf.as_slice()).is_err());
        buf[5..9].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(
            read_request(buf.as_slice()).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert!(request(Vec::new(), Kind::Png, &[]).is_err());
    }

    #[test]
    fn a_portrait_reply_is_complete_and_bounded() {
        let mut buf = vec![];
        write_portrait(&mut buf, Kind::Gif, &[1, 2, 3]).unwrap();
        assert_eq!(read_portrait(buf.as_slice()).unwrap(), [1, 2, 3]);
        assert!((0..buf.len()).all(|n| read_portrait(&buf[..n]).is_err()));
        for (byte, value) in [(0, 0), (4, 2), (5, 1), (8, 0), (8, 4)] {
            let mut wrong = buf.clone();
            wrong[byte] = value;
            assert!(read_portrait(wrong.as_slice()).is_err());
        }
        buf.push(0);
        assert!(read_portrait(buf.as_slice()).is_err());
        assert!(write_portrait(Vec::new(), Kind::Jpeg, &[1]).is_err());
        assert!(write_portrait(Vec::new(), Kind::Png, &[0; MAX_PORTRAIT + 1]).is_err());
    }

    #[test]
    fn reject_partial_extra_or_inconsistent_frames() {
        let p = Picture {
            width: 1,
            height: 1,
            frames: vec![Frame {
                delay_ms: 20,
                rgba: vec![1, 2, 3, 4],
            }],
        };
        let mut buf = vec![];
        p.write(&mut buf, Kind::Gif).unwrap();
        assert_eq!(
            Picture::read(buf.as_slice(), Kind::Gif).unwrap().frames[0].rgba,
            [1, 2, 3, 4]
        );
        for n in 0..buf.len() {
            assert!(Picture::read(&buf[..n], Kind::Gif).is_err());
        }
        assert!(Picture::read(buf.as_slice(), Kind::Png).is_err());
        for (byte, value) in [
            (0, 0),
            (5, 255),
            (12, 0),
            (13, 0),
            (13, 121),
            (14, 255),
            (17, 0),
        ] {
            let mut malformed = buf.clone();
            malformed[byte] = value;
            assert!(Picture::read(malformed.as_slice(), Kind::Gif).is_err());
        }
        buf.push(0);
        assert!(Picture::read(buf.as_slice(), Kind::Gif).is_err());
        assert!(frame_size(Kind::Gif, MAX_WIDTH, MAX_HEIGHT, MAX_FRAMES).is_err());
        assert!(frame_size(Kind::Jpeg, 1, 1, 2).is_err());
        assert!(elapsed(Kind::Gif, MAX_DURATION_MS, 20).is_err());
    }
}
