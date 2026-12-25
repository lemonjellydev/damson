//! Direct messages, file transfers and receipts on an already authenticated, encrypted stream.
//!
//! Each frame starts with a one-byte kind, a 128-bit message ID and a 32-bit
//! payload length in bytes. Integers are big-endian.
//! The connection supplies the peer identity. A frame cannot select a peer.
//!
//! Set deadlines on the stream. Close it on any error, including partial I/O.
//! Reads and writes may block and must run off the UI thread.

use crate::{MAX_TEXT_BYTES, file::Packet, validate};
use std::borrow::Cow;
use std::io::{self, Read, Write};

const TEXT: u8 = 1;
const RECEIPT: u8 = 2;

#[derive(Eq, PartialEq)]
pub enum Frame {
    Message { id: u128, text: String },
    Receipt { id: u128 },
    File { id: u128, packet: Packet },
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

impl Frame {
    /// Read one frame. Reject a bad header before allocating or reading its body.
    pub fn read_from(stream: &mut impl Read) -> io::Result<Self> {
        let mut kind = [0];
        let mut id = [0; 16];
        let mut size = [0; 4];
        stream.read_exact(&mut kind)?;
        stream.read_exact(&mut id)?;
        stream.read_exact(&mut size)?;
        let id = u128::from_be_bytes(id);
        let len = u32::from_be_bytes(size) as usize;
        match (kind[0], len) {
            (RECEIPT, 0) => Ok(Self::Receipt { id }),
            (TEXT, 1..=MAX_TEXT_BYTES) => {
                let mut bytes = vec![0; len];
                stream.read_exact(&mut bytes)?;
                let text = String::from_utf8(bytes).map_err(|_| invalid())?;
                validate::<()>(&text).map_err(|_| invalid())?;
                Ok(Self::Message { id, text })
            }
            (kind, len) => Ok(Self::File {
                id,
                packet: Packet::read(kind, len, stream)?,
            }),
        }
    }

    /// Write one complete frame. The caller owns flushing and delivery status.
    /// Only write a message after saving it, and a receipt after accepting it.
    pub fn write_to(&self, stream: &mut impl Write) -> io::Result<()> {
        let (kind, id, body) = match self {
            Self::Message { id, text } => {
                validate::<()>(text).map_err(|_| io::ErrorKind::InvalidInput)?;
                (TEXT, id, Cow::Borrowed(text.as_bytes()))
            }
            Self::Receipt { id } => (RECEIPT, id, Cow::Borrowed(&[][..])),
            Self::File { id, packet } => {
                let (kind, body) = packet.encode()?;
                (kind, id, body)
            }
        };
        stream.write_all(&[kind])?;
        stream.write_all(&id.to_be_bytes())?;
        stream.write_all(&(body.len() as u32).to_be_bytes())?;
        stream.write_all(&body)
    }
}
