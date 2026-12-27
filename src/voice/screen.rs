//! Live screen updates inside an authenticated call. The enclosing call ID
//! scopes both counters. Neither counter is reused during a call. A picture
//! travels in pieces so that voice can go between them on the same stream.
use super::{SAMPLES, Samples};
use std::io;

pub(super) const KIND: u8 = 14;
const HEADER: usize = 1 + 4 + 4;
/// Every piece of a picture except the last has exactly this size.
pub const PIECE_BYTES: usize = crate::file::CHUNK_BYTES;
pub const MAX_PICTURE: usize = 16 * PIECE_BYTES;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct View {
    pub share: u32,
    pub watch: u32,
}

#[derive(PartialEq, Eq)]
pub enum Screen {
    Offer {
        share: u32,
        audio: bool,
    },
    Stop {
        share: u32,
    },
    Watch(View),
    Leave(View),
    Next(View),
    Piece {
        view: View,
        last: bool,
        bytes: Vec<u8>,
    },
    /// Confirms one piece. The sender limits how many are unconfirmed.
    Got(View),
    Sound(View, Samples),
}

pub(super) fn valid_size(size: usize) -> bool {
    matches!(size, 5 | 6) || (HEADER..=HEADER + 1 + PIECE_BYTES).contains(&size)
}

fn valid_piece(last: bool, size: usize) -> bool {
    size == PIECE_BYTES || (last && (1..PIECE_BYTES).contains(&size))
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

impl Screen {
    pub(super) fn decode(bytes: &[u8]) -> io::Result<Self> {
        if !valid_size(bytes.len()) {
            return Err(invalid());
        }
        let share = u32::from_be_bytes(bytes[1..5].try_into().unwrap());
        if share == 0 {
            return Err(invalid());
        }
        match bytes {
            [0, _, _, _, _, audio @ 0..=1] => {
                return Ok(Self::Offer {
                    share,
                    audio: *audio == 1,
                });
            }
            [1, _, _, _, _] => return Ok(Self::Stop { share }),
            _ if bytes.len() < HEADER => return Err(invalid()),
            _ => {}
        }
        let watch = u32::from_be_bytes(bytes[5..HEADER].try_into().unwrap());
        if watch == 0 {
            return Err(invalid());
        }
        let view = View { share, watch };
        let body = &bytes[HEADER..];
        match (bytes[0], body.len()) {
            (2, 0) => Ok(Self::Watch(view)),
            (3, 0) => Ok(Self::Leave(view)),
            (4, 0) => Ok(Self::Next(view)),
            (5, 1..) if body[0] <= 1 && valid_piece(body[0] == 1, body.len() - 1) => {
                Ok(Self::Piece {
                    view,
                    last: body[0] == 1,
                    bytes: body[1..].to_vec(),
                })
            }
            (6, n) if n == SAMPLES * 2 => {
                let mut samples = Box::new([0; SAMPLES]);
                for (s, pair) in samples.iter_mut().zip(body.as_chunks::<2>().0) {
                    *s = i16::from_le_bytes(*pair);
                }
                Ok(Self::Sound(view, samples))
            }
            (7, 0) => Ok(Self::Got(view)),
            _ => Err(invalid()),
        }
    }

    pub(super) fn encode(&self) -> io::Result<(u8, Vec<u8>)> {
        let (op, share, watch) = match *self {
            Self::Offer { share, .. } => (0, share, None),
            Self::Stop { share } => (1, share, None),
            Self::Watch(v) => (2, v.share, Some(v.watch)),
            Self::Leave(v) => (3, v.share, Some(v.watch)),
            Self::Next(v) => (4, v.share, Some(v.watch)),
            Self::Piece { view: v, .. } => (5, v.share, Some(v.watch)),
            Self::Sound(v, _) => (6, v.share, Some(v.watch)),
            Self::Got(v) => (7, v.share, Some(v.watch)),
        };
        if share == 0 || watch == Some(0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut bytes = vec![op];
        bytes.extend_from_slice(&share.to_be_bytes());
        if let Some(id) = watch {
            bytes.extend_from_slice(&id.to_be_bytes());
        }
        match self {
            Self::Offer { audio, .. } => bytes.push(u8::from(*audio)),
            Self::Piece {
                last, bytes: data, ..
            } => {
                if !valid_piece(*last, data.len()) {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                bytes.push(u8::from(*last));
                bytes.extend_from_slice(data);
            }
            Self::Sound(_, samples) => {
                for sample in samples.iter() {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                }
            }
            _ => {}
        }
        Ok((KIND, bytes))
    }
}
