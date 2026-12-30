//! What friends exchange about texts that both of them have: reactions, read
//! marks and typing. Neither quotes nor names of a text are ever transmitted.

use crate::history::Key;
use crate::{IncomingKey, MessageKey, PeerId};
use std::io;

const REACTION: u8 = 22;
const REACTED: u8 = 23;
const READ: u8 = 24;
const TYPING: u8 = 25;

/// Number of smileys that this version knows. Their order never changes.
pub const SMILEYS: u32 = 12;

/// Smileys by one person under one text. Bit n stands for smiley n.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Smileys(pub u64);

impl Smileys {
    /// Leaves out what only later versions know.
    pub fn known(self) -> Self {
        Self(self.0 & ((1 << SMILEYS) - 1))
    }

    pub fn has(self, smiley: u32) -> bool {
        smiley < SMILEYS && self.0 & (1 << smiley) != 0
    }

    pub fn toggled(self, smiley: u32) -> Self {
        let bit = if smiley < SMILEYS { 1 << smiley } else { 0 };
        Self(self.0 ^ bit)
    }
}

/// A text in this conversation, seen from the side that sends the frame.
/// Both sides choose their message IDs independently.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reference {
    /// Written by the sender of the frame, not by its recipient.
    pub own: bool,
    pub message: u128,
}

impl Reference {
    pub(crate) const BYTES: usize = 1 + 16;

    pub fn to(key: Key) -> Self {
        match key {
            Key::Outgoing(key) => Self {
                own: true,
                message: key.message,
            },
            Key::Incoming(key) => Self {
                own: false,
                message: key.message,
            },
        }
    }

    /// The local key of a reference that this peer sent.
    pub fn from_peer(self, peer: PeerId) -> Key {
        let message = self.message;
        if self.own {
            let sender = peer;
            Key::Incoming(IncomingKey { sender, message })
        } else {
            let recipient = peer;
            Key::Outgoing(MessageKey { recipient, message })
        }
    }

    pub(crate) fn encode(self) -> [u8; Self::BYTES] {
        let mut bytes = [0; Self::BYTES];
        bytes[0] = u8::from(self.own);
        bytes[1..].copy_from_slice(&self.message.to_be_bytes());
        bytes
    }

    pub(crate) fn decode(bytes: &[u8]) -> io::Result<Self> {
        let (own, message) = bytes.split_first().ok_or_else(invalid)?;
        Ok(Self {
            own: match own {
                0 => false,
                1 => true,
                _ => return Err(invalid()),
            },
            message: u128::from_be_bytes(message.try_into().map_err(|_| invalid())?),
        })
    }
}

/// The frame ID is the ID of the text, or zero for `Typing`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Packet {
    /// All smileys of the sender under this text. Replaces the earlier ones.
    Reaction {
        own: bool,
        smileys: Smileys,
    },
    /// Repeats a reaction after it was saved.
    Reacted {
        own: bool,
        smileys: Smileys,
    },
    /// The sender has read the recipient's texts up to this one.
    Read,
    Typing(bool),
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

pub(crate) fn owns(kind: u8) -> bool {
    (REACTION..=TYPING).contains(&kind)
}

pub(crate) fn valid_header(kind: u8, id: u128, size: usize) -> bool {
    match kind {
        REACTION | REACTED => size == 1 + 8,
        READ => size == 0,
        TYPING => id == 0 && size == 1,
        _ => false,
    }
}

impl Packet {
    pub(crate) fn encode(self) -> (u8, Vec<u8>) {
        let smile = |own: bool, smileys: Smileys| {
            let mut body = vec![u8::from(own)];
            body.extend_from_slice(&smileys.0.to_be_bytes());
            body
        };
        match self {
            Self::Reaction { own, smileys } => (REACTION, smile(own, smileys)),
            Self::Reacted { own, smileys } => (REACTED, smile(own, smileys)),
            Self::Read => (READ, Vec::new()),
            Self::Typing(on) => (TYPING, vec![u8::from(on)]),
        }
    }

    pub(crate) fn decode(kind: u8, body: &[u8]) -> io::Result<Self> {
        let flag = |byte: Option<&u8>| match byte {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(invalid()),
        };
        let own = flag(body.first());
        let smileys = || {
            let bytes = body.get(1..).and_then(|b| b.try_into().ok());
            let bytes = bytes.ok_or_else(invalid)?;
            Ok::<_, io::Error>(Smileys(u64::from_be_bytes(bytes)))
        };
        Ok(match kind {
            REACTION => Self::Reaction {
                own: own?,
                smileys: smileys()?,
            },
            REACTED => Self::Reacted {
                own: own?,
                smileys: smileys()?,
            },
            READ if body.is_empty() => Self::Read,
            TYPING if body.len() == 1 => Self::Typing(own?),
            _ => return Err(invalid()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::Frame;

    fn bytes(frame: &Frame) -> Vec<u8> {
        let mut bytes = Vec::new();
        frame.write_to(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn frames_survive_the_wire_and_every_other_value_is_refused() {
        let smileys = Smileys(1 << 63 | 5);
        for (id, packet) in [
            (7, Packet::Reaction { own: true, smileys }),
            (
                0,
                Packet::Reacted {
                    own: false,
                    smileys,
                },
            ),
            (u128::MAX, Packet::Read),
            (0, Packet::Typing(true)),
            (0, Packet::Typing(false)),
        ] {
            let frame = Frame::Social { id, packet };
            let sent = bytes(&frame);
            assert!(Frame::read_from(&mut &sent[..]).unwrap() == frame);
            for end in 0..sent.len() {
                assert!(Frame::read_from(&mut &sent[..end]).is_err());
            }
            // One byte more or less than this kind has.
            let size = sent.len() - 21;
            for size in [Some(size + 1), size.checked_sub(1)].into_iter().flatten() {
                let mut wrong = sent.clone();
                wrong[17..21].copy_from_slice(&(size as u32).to_be_bytes());
                wrong.resize(21 + size, 0);
                assert!(Frame::read_from(&mut &wrong[..]).is_err());
            }
            if size > 0 {
                let mut wrong = sent.clone();
                wrong[21] = 2;
                assert!(Frame::read_from(&mut &wrong[..]).is_err());
            }
        }
        let packet = Packet::Typing(true);
        let frame = Frame::Social { id: 1, packet };
        assert!(frame.write_to(&mut Vec::new()).is_err());
    }

    #[test]
    fn a_reply_names_a_text_from_the_other_point_of_view() {
        let (us, them) = (PeerId(1), PeerId(2));
        for own in [false, true] {
            let to = Reference { own, message: 9 };
            let frame = Frame::Reply {
                id: 4,
                to,
                text: "Yes".into(),
            };
            let mut sent = bytes(&frame);
            assert!(Frame::read_from(&mut &sent[..]).unwrap() == frame);
            sent[21] = 2;
            assert!(Frame::read_from(&mut &sent[..]).is_err());
            // What is outgoing here is incoming there.
            let here = to.from_peer(them);
            assert_eq!(matches!(here, Key::Incoming(_)), own);
            assert!(here.peer() == them);
            let there = Reference::to(here).from_peer(us);
            assert_eq!(matches!(there, Key::Incoming(_)), !own);
        }
        // A reference without a text, or with a blank one.
        for text in ["", " "] {
            let to = Reference {
                own: true,
                message: 9,
            };
            let text = text.into();
            let frame = Frame::Reply { id: 4, to, text };
            assert!(frame.write_to(&mut Vec::new()).is_err());
        }
        // No text answers itself.
        let to = Reference {
            own: true,
            message: 4,
        };
        let text = "Yes".into();
        let frame = Frame::Reply { id: 4, to, text };
        assert!(frame.write_to(&mut Vec::new()).is_err());
    }

    #[test]
    fn only_known_smileys_are_kept() {
        let all = Smileys(u64::MAX).known();
        assert_eq!(all.0.count_ones(), SMILEYS);
        assert!(all.has(0) && all.has(SMILEYS - 1) && !all.has(SMILEYS));
        assert!(!Smileys(u64::MAX).has(63) && !Smileys(u64::MAX).has(64));
        let one = Smileys::default().toggled(3);
        assert!(one.has(3) && one.toggled(3) == Smileys::default());
        assert_eq!(one.toggled(SMILEYS).toggled(64), one);
    }
}
