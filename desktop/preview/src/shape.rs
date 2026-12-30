//! The form of a profile picture, checked before a decoder reads it. Only the
//! parts that [`super::Kind::Portrait`] produces are allowed. That bounds the
//! work of the decoder and leaves no room for metadata.
use super::{Kind, MAX_FRAMES, MAX_PORTRAIT, PORTRAIT_SIDE};

/// The kind of an acceptable profile picture. Its pixels can still be damaged.
pub fn portrait_kind(bytes: &[u8]) -> Option<Kind> {
    if bytes.len() > MAX_PORTRAIT {
        return None;
    }
    if let Some(rest) = bytes.strip_prefix(b"\x89PNG\r\n\x1a\n") {
        png(rest)?;
        return Some(Kind::Png);
    }
    gif(bytes.strip_prefix(b"GIF89a")?)?;
    Some(Kind::Gif)
}

fn allow(condition: bool) -> Option<()> {
    condition.then_some(())
}

fn take<'a, const N: usize>(data: &mut &'a [u8]) -> Option<&'a [u8; N]> {
    let (part, rest) = data.split_first_chunk()?;
    *data = rest;
    Some(part)
}

fn skip(data: &mut &[u8], count: usize) -> Option<()> {
    *data = data.get(count..)?;
    Some(())
}

fn square(width: u32, height: u32) -> Option<()> {
    allow(width == height && (1..=PORTRAIT_SIDE).contains(&width))
}

fn png(mut data: &[u8]) -> Option<()> {
    let mut first = true;
    loop {
        let size = u32::from_be_bytes(*take(&mut data)?);
        let name = take::<4>(&mut data)?;
        let body = data;
        // The checksum follows the content.
        skip(&mut data, usize::try_from(size).ok()?.checked_add(4)?)?;
        match (name, first) {
            (b"IHDR", true) => {
                let mut sides = body;
                let width = u32::from_be_bytes(*take(&mut sides)?);
                square(width, u32::from_be_bytes(*take(&mut sides)?))?;
                allow(size == 13)?;
            }
            (b"PLTE" | b"tRNS" | b"IDAT", false) => {}
            (b"IEND", false) => return allow(size == 0 && data.is_empty()),
            _ => return None,
        }
        first = false;
    }
}

/// Colors that follow a descriptor with these flags.
fn colors(data: &mut &[u8], flags: u8) -> Option<()> {
    match flags & 0x80 {
        0 => Some(()),
        _ => skip(data, 3 << ((flags & 7) + 1)),
    }
}

fn gif(mut data: &[u8]) -> Option<()> {
    let pair = |low, high| u32::from(u16::from_le_bytes([low, high]));
    let &[a, b, c, d, flags, _, _] = take(&mut data)?;
    let side = pair(a, b);
    square(side, pair(c, d))?;
    colors(&mut data, flags)?;
    let mut frames = 0;
    loop {
        match take(&mut data)? {
            b"," => {
                let &[a, b, c, d, e, f, g, h, flags] = take(&mut data)?;
                let (x, y, width, height) = (pair(a, b), pair(c, d), pair(e, f), pair(g, h));
                allow(width > 0 && height > 0 && x + width <= side && y + height <= side)?;
                frames += 1;
                allow(frames <= MAX_FRAMES)?;
                colors(&mut data, flags)?;
                // Code size, then blocks of pixels up to an empty one.
                skip(&mut data, 1)?;
                while let &[size] = take(&mut data)?
                    && size > 0
                {
                    skip(&mut data, size.into())?;
                }
            }
            b"!" => match take(&mut data)? {
                // Delay and transparency of the next frame.
                b"\xf9" => {
                    let &[4, _, _, _, _, 0] = take(&mut data)? else {
                        return None;
                    };
                }
                // How often the animation repeats.
                b"\xff" => {
                    allow(take(&mut data)? == b"\x0bNETSCAPE2.0")?;
                    let &[3, 1, _, _, 0] = take(&mut data)? else {
                        return None;
                    };
                }
                _ => return None,
            },
            b";" => return allow(frames > 0 && data.is_empty()),
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let size = (body.len() as u32).to_be_bytes();
        [&size[..], name, body, &[0; 4]].concat()
    }

    fn still(width: u32, height: u32, extra: &[Vec<u8>]) -> Vec<u8> {
        let sides = [width.to_be_bytes(), height.to_be_bytes()].concat();
        let head = chunk(b"IHDR", &[&sides[..], &[8, 6, 0, 0, 0]].concat());
        let mut all = vec![b"\x89PNG\r\n\x1a\n".to_vec(), head];
        all.extend_from_slice(extra);
        all.extend([chunk(b"IDAT", b"pixels"), chunk(b"IEND", b"")]);
        all.concat()
    }

    fn moving(side: u16, parts: &[&[u8]]) -> Vec<u8> {
        let side = side.to_le_bytes();
        let screen = [side[0], side[1], side[0], side[1], 0x80, 0, 0];
        [&b"GIF89a"[..], &screen, &[0; 6], &parts.concat(), b";"].concat()
    }

    /// A frame of 8 by 8 pixels at this place.
    fn frame(x: u8) -> Vec<u8> {
        let place = [b',', x, 0, 0, 0, 8, 0, 8, 0, 0x80];
        [&place[..], &[0; 6], &[2], &[3, 1, 2, 3], &[1, 9], &[0]].concat()
    }

    const PAUSE: &[u8] = b"!\xf9\x04\0\x05\0\0\0";
    const AGAIN: &[u8] = b"!\xff\x0bNETSCAPE2.0\x03\x01\0\0\0";

    #[test]
    fn plain_pictures_are_accepted() {
        assert!(portrait_kind(&still(1, 1, &[])) == Some(Kind::Png));
        let colors = [chunk(b"PLTE", &[0; 6]), chunk(b"tRNS", &[0])];
        assert!(portrait_kind(&still(256, 256, &colors)) == Some(Kind::Png));
        let parts = [AGAIN, PAUSE, &frame(0), PAUSE, &frame(8)];
        assert!(portrait_kind(&moving(16, &parts)) == Some(Kind::Gif));
    }

    #[test]
    fn other_sizes_and_shapes_are_refused() {
        for (width, height) in [(257, 257), (0, 0), (4, 5), (u32::MAX, u32::MAX)] {
            assert!(portrait_kind(&still(width, height, &[])).is_none());
        }
        assert!(portrait_kind(&moving(257, &[&frame(0)])).is_none());
        assert!(
            portrait_kind(&moving(16, &[&frame(9)])).is_none(),
            "outside"
        );
        assert!(portrait_kind(&moving(4, &[&frame(0)])).is_none(), "larger");
        assert!(portrait_kind(&moving(16, &[AGAIN])).is_none(), "no frame");
        let many = |count| moving(8, &vec![&frame(0)[..]; count]);
        assert!(portrait_kind(&many(MAX_FRAMES)).is_some());
        assert!(portrait_kind(&many(MAX_FRAMES + 1)).is_none());
        let mut long = still(4, 4, &[chunk(b"IDAT", &vec![0; MAX_PORTRAIT])]);
        assert!(portrait_kind(&long).is_none());
        long.truncate(MAX_PORTRAIT);
        assert!(portrait_kind(&long).is_none());
    }

    #[test]
    fn nothing_can_be_hidden_beside_the_pixels() {
        for name in [b"tEXt", b"eXIf", b"acTL", b"IHDR", b"abCd"] {
            assert!(portrait_kind(&still(4, 4, &[chunk(name, &[0; 13])])).is_none());
        }
        let comment: &[u8] = b"!\xfe\x04note\0";
        let other: &[u8] = b"!\xff\x0bXMP DataXMP\x03\x01\0\0\0";
        let text: &[u8] = b"!\x01\x0c123456789012\0";
        for part in [comment, other, text, b"\0"] {
            assert!(portrait_kind(&moving(16, &[part, &frame(0)])).is_none());
        }
        for mut data in [still(4, 4, &[]), moving(16, &[&frame(0)])] {
            data.push(0);
            assert!(portrait_kind(&data).is_none(), "behind the end");
        }
    }

    #[test]
    fn every_shortened_or_changed_file_is_handled() {
        let parts = [AGAIN, PAUSE, &frame(0), &frame(8)];
        for data in [still(4, 4, &[]), moving(16, &parts)] {
            for end in 0..data.len() {
                assert!(portrait_kind(&data[..end]).is_none(), "{end}");
            }
            for at in 0..data.len() {
                for value in [0, 1, 0x7f, 0x80, 0xff] {
                    let mut data = data.clone();
                    data[at] = value;
                    let _ = portrait_kind(&data);
                }
            }
        }
    }
}
