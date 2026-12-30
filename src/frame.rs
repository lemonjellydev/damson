//! Frames on an authenticated, encrypted conversation stream.
//!
//! Each frame starts with a one-byte kind, a 128-bit message ID and a 32-bit
//! payload length in bytes. Integers are big-endian.
//! The connection supplies the peer identity. A frame cannot select a peer.
//!
//! Set deadlines on the stream. Close it on a fatal error or expired deadline.
//! Reads and writes may block and must run off the UI thread.

use crate::{MAX_TEXT_BYTES, file::Packet, social::Reference, validate};
use std::borrow::Cow;
use std::io::{self, Read, Write};

const TEXT: u8 = 1;
const RECEIPT: u8 = 2;
const STATUS: u8 = 3;
const REPLY: u8 = 21;
const MIN_REPLY: usize = Reference::BYTES + 1;
const MAX_REPLY: usize = Reference::BYTES + MAX_TEXT_BYTES;
const STATUS_CHARS: usize = 128;
const STATUS_BYTES: usize = 4 * STATUS_CHARS;

/// Shared character restrictions for single-line labels. Each field supplies
/// its own length limit and determines whether joiners are permitted.
pub fn valid_line(value: &str) -> bool {
    value.trim() == value
        && !value.chars().any(|c| {
            c.is_control()
                || matches!(c, '\u{061c}' | '\u{200b}' | '\u{200e}' | '\u{200f}'
                | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
        })
}

/// The name that a profile gives itself. Joiners could make two names look the same.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.chars().count() <= 32
        && valid_line(name)
        && !name.contains(['\u{200c}', '\u{200d}'])
}

/// A single line of up to 128 Unicode scalar values. Empty clears the status.
/// Joiners are used in many scripts and in emoji sequences.
pub fn valid_status(value: &str) -> bool {
    value.len() <= STATUS_BYTES
        && value.chars().count() <= STATUS_CHARS
        && valid_line(value)
        && (value.is_empty()
            || value
                .chars()
                .any(|c| !c.is_whitespace() && !matches!(c, '\u{200c}' | '\u{200d}')))
}

#[derive(Eq, PartialEq)]
pub enum Frame {
    /// Session metadata. Its reserved ID is zero and it has no receipt.
    Status(String),
    Message {
        id: u128,
        text: String,
    },
    /// A message about an earlier text. It has the same receipt.
    Reply {
        id: u128,
        to: Reference,
        text: String,
    },
    Receipt {
        id: u128,
    },
    File {
        id: u128,
        packet: Packet,
    },
    Call {
        id: u128,
        packet: crate::voice::Packet,
    },
    /// Session metadata without a receipt.
    Details {
        id: u128,
        packet: crate::details::Packet,
    },
    Social {
        id: u128,
        packet: crate::social::Packet,
    },
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

const HEADER: usize = 1 + 16 + 4;

/// Buffered input for exactly one frame. A partial read never consumes bytes
/// from the next frame and never reserves space for an unchecked payload.
#[derive(Default)]
pub struct Decoder {
    header: [u8; HEADER],
    filled: usize,
    payload: Vec<u8>,
}

impl Decoder {
    /// Whether a partial frame is waiting for more bytes from this stream.
    pub fn started(&self) -> bool {
        self.filled != 0
    }

    /// Resume on the same stream after WouldBlock. Discard this decoder and
    /// close the connection on any other error.
    pub fn read(&mut self, stream: &mut impl Read) -> io::Result<Frame> {
        while self.filled < HEADER {
            self.filled += read_some(stream, &mut self.header[self.filled..])?;
            if self.filled == HEADER {
                let kind = self.header[0];
                let id = u128::from_be_bytes(self.header[1..17].try_into().unwrap());
                let size = u32::from_be_bytes(self.header[17..].try_into().unwrap()) as usize;
                match (kind, size) {
                    (STATUS, 0..=STATUS_BYTES) if id == 0 => {}
                    (TEXT, 1..=MAX_TEXT_BYTES) | (RECEIPT, 0) => {}
                    (REPLY, MIN_REPLY..=MAX_REPLY) => {}
                    _ if crate::social::valid_header(kind, id, size) => {}
                    _ if crate::details::valid_header(kind, id, size) => {}
                    _ if Packet::valid_header(kind, size) || crate::voice::valid(kind, size) => {}
                    _ => return Err(invalid()),
                }
                self.payload.resize(size, 0);
            }
        }
        while self.filled - HEADER < self.payload.len() {
            self.filled += read_some(stream, &mut self.payload[self.filled - HEADER..])?;
        }
        let id = u128::from_be_bytes(self.header[1..17].try_into().unwrap());
        self.filled = 0;
        let payload = std::mem::take(&mut self.payload);
        match self.header[0] {
            STATUS => {
                let value = String::from_utf8(payload).map_err(|_| invalid())?;
                if !valid_status(&value) {
                    return Err(invalid());
                }
                Ok(Frame::Status(value))
            }
            RECEIPT => Ok(Frame::Receipt { id }),
            TEXT => {
                let text = String::from_utf8(payload).map_err(|_| invalid())?;
                validate::<()>(&text).map_err(|_| invalid())?;
                Ok(Frame::Message { id, text })
            }
            REPLY => {
                let mut payload = payload;
                let text = payload.split_off(Reference::BYTES);
                let to = Reference::decode(&payload)?;
                let text = String::from_utf8(text).map_err(|_| invalid())?;
                validate::<()>(&text).map_err(|_| invalid())?;
                if to.own && to.message == id {
                    return Err(invalid());
                }
                Ok(Frame::Reply { id, to, text })
            }
            kind if crate::social::owns(kind) => Ok(Frame::Social {
                id,
                packet: crate::social::Packet::decode(kind, &payload)?,
            }),
            kind if crate::details::owns(kind) => Ok(Frame::Details {
                id,
                packet: crate::details::Packet::decode(kind, payload)?,
            }),
            kind if crate::voice::valid(kind, payload.len()) => Ok(Frame::Call {
                id,
                packet: crate::voice::decode(kind, &payload)?,
            }),
            kind => Ok(Frame::File {
                id,
                packet: Packet::decode(kind, payload)?,
            }),
        }
    }
}

fn read_some(stream: &mut impl Read, bytes: &mut [u8]) -> io::Result<usize> {
    loop {
        match stream.read(bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) if n > bytes.len() => return Err(invalid()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

impl Frame {
    /// Read one frame. Reject a bad header before allocating or reading its body.
    pub fn read_from(stream: &mut impl Read) -> io::Result<Self> {
        Decoder::default().read(stream)
    }

    /// Write one complete frame. The caller owns flushing and delivery status.
    /// Only write a message after saving it, and a receipt after accepting it.
    pub fn write_to(&self, stream: &mut impl Write) -> io::Result<()> {
        let (kind, id, body) = match self {
            Self::Message { id, text } => {
                validate::<()>(text).map_err(|_| io::ErrorKind::InvalidInput)?;
                (TEXT, id, Cow::Borrowed(text.as_bytes()))
            }
            Self::Reply { id, to, text } => {
                validate::<()>(text).map_err(|_| io::ErrorKind::InvalidInput)?;
                if to.own && to.message == *id {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let mut body = to.encode().to_vec();
                body.extend_from_slice(text.as_bytes());
                (REPLY, id, Cow::Owned(body))
            }
            Self::Social { id, packet } => {
                let (kind, body) = packet.encode();
                if !crate::social::valid_header(kind, *id, body.len()) {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                (kind, id, Cow::Owned(body))
            }
            Self::Status(value) => {
                if !valid_status(value) {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                (STATUS, &0, Cow::Borrowed(value.as_bytes()))
            }
            Self::Receipt { id } => (RECEIPT, id, Cow::Borrowed(&[][..])),
            Self::Details { id, packet } => {
                let (kind, body) = packet.encode()?;
                if !crate::details::valid_header(kind, *id, body.len()) {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                (kind, id, Cow::Owned(body))
            }
            Self::Call { id, packet } => {
                let (kind, body) = crate::voice::encode(packet)?;
                (kind, id, Cow::Owned(body))
            }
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
