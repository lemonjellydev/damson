//! File offers and transfer frames on an authenticated session.
//!
//! The sender assigns the ID for each direction. Refusal travels toward
//! the sender and cancellation travels toward the receiver. A file receipt
//! is always distinct from a text receipt, even if the two IDs coincide.

mod name;

pub use name::{FileName, Unsuitable};
use std::borrow::Cow;
use std::io::{self, Read};

/// Limit on live offers. The storage reader keeps its own compatibility limit.
pub const MAX_FILE_BYTES: u64 = 100_000_000;
pub const CHUNK_BYTES: usize = 16 * 1024;
pub const WINDOW_BYTES: u64 = 4 * CHUNK_BYTES as u64;

const OFFER: u8 = 4;
const ACCEPT: u8 = 5;
const CHUNK: u8 = 6;
const PROGRESS: u8 = 7;
const END: u8 = 8;
const CANCEL: u8 = 9;
const REFUSE: u8 = 10;
const SAVED: u8 = 11;
const MAX_OFFER: usize = 8 + FileName::MAX_BYTES;

/// Only an explicit Accept permits content. Progress acknowledges bytes
/// written so far. Only Saved acknowledges durable publication.
#[derive(PartialEq, Eq)]
pub enum Packet {
    Offer { name: FileName, size: u64 },
    Accept,
    Chunk(Vec<u8>),
    Progress(u64),
    End([u8; 32]),
    Cancel,
    Refuse,
    Saved,
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn count(input: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0; 8];
    input.read_exact(&mut bytes)?;
    let value = u64::from_be_bytes(bytes);
    if value > MAX_FILE_BYTES {
        return Err(invalid());
    }
    Ok(value)
}

impl Packet {
    pub(crate) fn read(kind: u8, len: usize, stream: &mut impl Read) -> io::Result<Self> {
        match (kind, len) {
            (OFFER, 9..=MAX_OFFER) => {
                let size = count(stream)?;
                let mut buf = [0; FileName::MAX_BYTES];
                let bytes = &mut buf[..len - 8];
                stream.read_exact(bytes)?;
                let name = std::str::from_utf8(bytes).map_err(|_| invalid())?;
                Ok(Self::Offer {
                    name: FileName::new(name).map_err(|_| invalid())?,
                    size,
                })
            }
            (ACCEPT, 0) => Ok(Self::Accept),
            (CHUNK, 1..=CHUNK_BYTES) => {
                let mut bytes = vec![0; len];
                stream.read_exact(&mut bytes)?;
                Ok(Self::Chunk(bytes))
            }
            (PROGRESS, 8) => {
                let n = count(stream)?;
                if n == 0 {
                    return Err(invalid());
                }
                Ok(Self::Progress(n))
            }
            (END, 32) => {
                let mut digest = [0; 32];
                stream.read_exact(&mut digest)?;
                Ok(Self::End(digest))
            }
            (CANCEL, 0) => Ok(Self::Cancel),
            (REFUSE, 0) => Ok(Self::Refuse),
            (SAVED, 0) => Ok(Self::Saved),
            _ => Err(invalid()),
        }
    }

    pub(crate) fn encode(&self) -> io::Result<(u8, Cow<'_, [u8]>)> {
        use Cow::{Borrowed, Owned};
        Ok(match self {
            Self::Offer { name, size } if *size <= MAX_FILE_BYTES => {
                let mut body = Vec::with_capacity(8 + name.as_str().len());
                body.extend_from_slice(&size.to_be_bytes());
                body.extend_from_slice(name.as_str().as_bytes());
                (OFFER, Owned(body))
            }
            Self::Accept => (ACCEPT, Borrowed(&[])),
            Self::Chunk(bytes) if (1..=CHUNK_BYTES).contains(&bytes.len()) => {
                (CHUNK, Borrowed(bytes))
            }
            Self::Progress(n @ 1..=MAX_FILE_BYTES) => (PROGRESS, Owned(n.to_be_bytes().to_vec())),
            Self::End(hash) => (END, Borrowed(hash)),
            Self::Cancel => (CANCEL, Borrowed(&[])),
            Self::Refuse => (REFUSE, Borrowed(&[])),
            Self::Saved => (SAVED, Borrowed(&[])),
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        })
    }
}
