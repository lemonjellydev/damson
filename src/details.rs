//! What a profile shows its friends: a name and an optional picture. The
//! picture is fetched separately in pieces that its receiver asks for.

use crate::frame::valid_name;
use std::io;

const DETAILS: u8 = 18;
const WANT: u8 = 19;
const PIECE: u8 = 20;

/// Encoded picture. A larger one is never offered or accepted.
pub const MAX_PICTURE: usize = 1024 * 1024;
/// Small enough that a queued text waits for one piece only.
pub const PIECE_BYTES: usize = 16 * 1024;

const DIGEST: usize = 32;
const PICTURE: usize = 4 + DIGEST;
const MAX_NAME: usize = 128;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PictureId {
    /// SHA-256 of the encoded picture.
    pub digest: [u8; DIGEST],
    pub size: u32,
}

impl PictureId {
    fn valid(&self) -> bool {
        (1..=MAX_PICTURE).contains(&(self.size as usize))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Details {
    pub name: String,
    pub picture: Option<PictureId>,
}

impl Details {
    pub fn valid(&self) -> bool {
        valid_name(&self.name) && self.picture.is_none_or(|p| p.valid())
    }
}

/// `Details` has the reserved ID zero. A request and its piece share a nonzero ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Packet {
    Details(Details),
    Want {
        digest: [u8; DIGEST],
        offset: u32,
    },
    /// No bytes: this picture is no longer available.
    Piece(Vec<u8>),
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

pub(crate) fn valid_header(kind: u8, id: u128, size: usize) -> bool {
    match kind {
        DETAILS => id == 0 && (2..=1 + MAX_NAME + PICTURE).contains(&size),
        WANT => id != 0 && size == DIGEST + 4,
        PIECE => id != 0 && size <= PIECE_BYTES,
        _ => false,
    }
}

pub(crate) fn owns(kind: u8) -> bool {
    (DETAILS..=PIECE).contains(&kind)
}

impl Packet {
    pub(crate) fn encode(&self) -> io::Result<(u8, Vec<u8>)> {
        match self {
            Self::Details(details) => {
                if !details.valid() {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let mut body = vec![details.name.len() as u8];
                body.extend_from_slice(details.name.as_bytes());
                if let Some(picture) = &details.picture {
                    body.extend_from_slice(&picture.size.to_be_bytes());
                    body.extend_from_slice(&picture.digest);
                }
                Ok((DETAILS, body))
            }
            Self::Want { digest, offset } => {
                let mut body = digest.to_vec();
                body.extend_from_slice(&offset.to_be_bytes());
                Ok((WANT, body))
            }
            Self::Piece(bytes) if bytes.len() <= PIECE_BYTES => Ok((PIECE, bytes.clone())),
            Self::Piece(_) => Err(io::ErrorKind::InvalidInput.into()),
        }
    }

    pub(crate) fn decode(kind: u8, body: Vec<u8>) -> io::Result<Self> {
        match kind {
            DETAILS => {
                let (len, rest) = body.split_first().ok_or_else(invalid)?;
                let (name, rest) = rest
                    .split_at_checked(usize::from(*len))
                    .ok_or_else(invalid)?;
                let picture = if rest.is_empty() {
                    None
                } else {
                    let (size, digest) = rest.split_first_chunk().ok_or_else(invalid)?;
                    Some(PictureId {
                        size: u32::from_be_bytes(*size),
                        digest: digest.try_into().map_err(|_| invalid())?,
                    })
                };
                let name = std::str::from_utf8(name).map_err(|_| invalid())?.to_owned();
                let details = Details { name, picture };
                if !details.valid() {
                    return Err(invalid());
                }
                Ok(Self::Details(details))
            }
            WANT => {
                let (digest, offset) = body.split_first_chunk().ok_or_else(invalid)?;
                Ok(Self::Want {
                    digest: *digest,
                    offset: u32::from_be_bytes(offset.try_into().map_err(|_| invalid())?),
                })
            }
            PIECE if body.len() <= PIECE_BYTES => Ok(Self::Piece(body)),
            _ => Err(invalid()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::Frame;

    fn sent(id: u128, packet: &Packet) -> Vec<u8> {
        let mut bytes = Vec::new();
        let packet = packet.clone();
        Frame::Details { id, packet }.write_to(&mut bytes).unwrap();
        bytes
    }

    fn picture(size: u32) -> Option<PictureId> {
        let digest = [7; DIGEST];
        Some(PictureId { digest, size })
    }

    #[test]
    fn every_packet_returns_unchanged_and_never_partially() {
        let details = |name: &str, picture| {
            let name = name.into();
            Packet::Details(Details { name, picture })
        };
        let digest = [9; DIGEST];
        for (id, packet) in [
            (0, details("N", None)),
            (0, details(&"é".repeat(32), picture(MAX_PICTURE as u32))),
            (1, Packet::Want { digest, offset: 5 }),
            (u128::MAX, Packet::Piece(vec![3; PIECE_BYTES])),
            (2, Packet::Piece(Vec::new())),
        ] {
            let bytes = sent(id, &packet);
            let read = Frame::read_from(&mut bytes.as_slice()).unwrap();
            assert!(read == Frame::Details { id, packet });
            for end in (0..bytes.len()).step_by(7) {
                assert!(Frame::read_from(&mut &bytes[..end]).is_err());
            }
        }
    }

    #[test]
    fn invalid_details_are_neither_sent_nor_accepted() {
        let name = |name: &str| Details {
            name: name.into(),
            picture: None,
        };
        let sized = |size| Details {
            name: "N".into(),
            picture: picture(size),
        };
        let long = "x".repeat(33);
        for details in [
            name(""),
            name(" N"),
            name("a\nb"),
            name("a\u{202e}b"),
            name(&long),
            sized(0),
            sized(MAX_PICTURE as u32 + 1),
        ] {
            let packet = Packet::Details(details);
            assert!(packet.encode().is_err());
        }
        let good = sent(0, &Packet::Details(sized(1)));
        let body = 21;
        for (at, value) in [
            // An ID, a longer name than there is, a shorter one, no size.
            (16, 1),
            (body, 255),
            (body, 0),
            (body + 1, b'\n'),
            (body + 5, 0),
        ] {
            let mut bytes = good.clone();
            bytes[at] = value;
            assert!(Frame::read_from(&mut bytes.as_slice()).is_err(), "{at}");
        }
        // Requests and pieces need an ID, and a piece has a limit.
        let mut want = sent(
            1,
            &Packet::Want {
                digest: [0; DIGEST],
                offset: 0,
            },
        );
        want[16] = 0;
        assert!(Frame::read_from(&mut want.as_slice()).is_err());
        let mut piece = sent(1, &Packet::Piece(vec![0; PIECE_BYTES]));
        piece[17..21].copy_from_slice(&(PIECE_BYTES as u32 + 1).to_be_bytes());
        piece.push(0);
        assert!(Frame::read_from(&mut piece.as_slice()).is_err());
    }
}
