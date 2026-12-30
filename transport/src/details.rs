//! Names and pictures of both profiles during one authenticated session. The
//! receiver asks for one piece at a time, so a picture never queues ahead of text.
use super::{Event, Frame, Session, status::Burst};
use damson_core::details::{Details, MAX_PICTURE, PIECE_BYTES, Packet, PictureId};
use std::io;
use std::time::{Duration, Instant};

const OUTGOING_INTERVAL: Duration = Duration::from_secs(1);
// A friend needs a picture once. Leave room for a few changes and retries.
const SERVED_BYTES: usize = 4 * MAX_PICTURE;
const SERVED_WINDOW: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
pub enum ProfileEvent {
    /// Read the current values from [`Session::peer_details`].
    Changed,
    /// Call [`Session::pump_pictures`] when nothing more urgent is waiting.
    Pending,
    /// The complete picture. Its digest is correct, its content is untrusted.
    Picture(PictureId, Vec<u8>),
    /// The friend no longer offers it, or sent something else.
    Unavailable(PictureId),
}

struct Request {
    id: u128,
    digest: [u8; 32],
    offset: usize,
}

struct Fetch {
    picture: PictureId,
    bytes: Vec<u8>,
    /// The request that belongs to this picture.
    request: Option<u128>,
}

impl Fetch {
    fn missing(&self) -> usize {
        (self.picture.size as usize - self.bytes.len()).min(PIECE_BYTES)
    }
}

#[derive(Default)]
pub(super) struct Shared {
    sent: Option<Details>,
    next: Option<Instant>,
    wanted: Option<Request>,
    served: usize,
    serving: Option<Instant>,
    peer: Option<Details>,
    burst: Burst,
    requests: u128,
    /// One request at a time, also after the picture changed.
    waiting: Option<u128>,
    fetch: Option<Fetch>,
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

impl Shared {
    fn receive(&mut self, id: u128, packet: Packet, now: Instant) -> io::Result<ProfileEvent> {
        match packet {
            Packet::Details(details) => {
                if !self.burst.admit(now) {
                    return Err(invalid());
                }
                let picture = details.picture;
                self.peer = Some(details);
                if self.fetch.as_ref().map(|f| f.picture) != picture {
                    self.fetch = None;
                }
                Ok(ProfileEvent::Changed)
            }
            Packet::Want { digest, offset } => {
                if self.wanted.is_some() {
                    return Err(invalid());
                }
                let offset = offset as usize;
                self.wanted = Some(Request { id, digest, offset });
                Ok(ProfileEvent::Pending)
            }
            Packet::Piece(piece) => {
                if self.waiting.take() != Some(id) {
                    return Err(invalid());
                }
                let Some(mut fetch) = self.fetch.take_if(|f| f.request == Some(id)) else {
                    // The answer to a request for an earlier picture.
                    return Ok(ProfileEvent::Pending);
                };
                if piece.is_empty() {
                    return Ok(ProfileEvent::Unavailable(fetch.picture));
                }
                if piece.len() != fetch.missing() {
                    return Err(invalid());
                }
                fetch.bytes.extend_from_slice(&piece);
                if fetch.missing() > 0 {
                    fetch.request = None;
                    self.fetch = Some(fetch);
                    return Ok(ProfileEvent::Pending);
                }
                let digest = digest(&fetch.bytes);
                Ok(if digest == fetch.picture.digest {
                    ProfileEvent::Picture(fetch.picture, fetch.bytes)
                } else {
                    ProfileEvent::Unavailable(fetch.picture)
                })
            }
        }
    }

    /// The answer to a pending request, from the picture that was offered last.
    fn answer(&mut self, mine: Option<&[u8]>, now: Instant) -> Option<(u128, Packet)> {
        let request = self.wanted.take()?;
        if self.serving.is_none_or(|end| now >= end) {
            (self.serving, self.served) = (Some(now + SERVED_WINDOW), 0);
        }
        let offered = self.sent.as_ref().and_then(|d| d.picture);
        let piece = mine
            .filter(|bytes| {
                offered
                    .is_some_and(|p| p.digest == request.digest && p.size as usize == bytes.len())
            })
            .and_then(|bytes| bytes.get(request.offset..))
            .map(|rest| &rest[..rest.len().min(PIECE_BYTES)])
            .filter(|piece| self.served + piece.len() <= SERVED_BYTES)
            .unwrap_or_default();
        self.served += piece.len();
        Some((request.id, Packet::Piece(piece.to_vec())))
    }

    fn ask(&mut self) -> Option<(u128, Packet)> {
        if self.waiting.is_some() {
            return None;
        }
        let fetch = self.fetch.as_mut()?;
        self.requests += 1;
        (self.waiting, fetch.request) = (Some(self.requests), Some(self.requests));
        let packet = Packet::Want {
            digest: fetch.picture.digest,
            offset: fetch.bytes.len() as u32,
        };
        Some((self.requests, packet))
    }
}

pub fn digest(bytes: &[u8]) -> [u8; 32] {
    let mut value = [0; 32];
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes);
    value.copy_from_slice(digest.as_ref());
    value
}

impl Session {
    /// Older versions show the name from pairing and no picture.
    pub fn supports_details(&self) -> bool {
        self.link
            .as_ref()
            .is_some_and(|link| link.protocol >= crate::tls::Protocol::Social)
    }

    pub fn peer_details(&self) -> Option<&Details> {
        self.details.peer.as_ref()
    }

    /// Call with the current saved values on each dispatch pass. Changes
    /// within one second coalesce. Returns true only if this wrote a frame.
    pub fn sync_details(&mut self, value: &Details, until: Instant) -> io::Result<bool> {
        if !self.supports_details()
            || self.details.sent.as_ref() == Some(value)
            || self.details.next.is_some_and(|at| Instant::now() < at)
        {
            return Ok(false);
        }
        let packet = Packet::Details(value.clone());
        self.write(Frame::Details { id: 0, packet }, self.pending.limit(until))?;
        self.details.sent = Some(value.clone());
        self.details.next = Some(Instant::now() + OUTGOING_INTERVAL);
        Ok(true)
    }

    pub fn fetches(&self, picture: PictureId) -> bool {
        self.details.fetch.as_ref().map(|f| f.picture) == Some(picture)
    }

    /// Start to fetch the picture that the friend shows now. Any other is ignored.
    pub fn fetch_picture(&mut self, picture: PictureId) {
        let offered = self.details.peer.as_ref().and_then(|d| d.picture);
        let fetching = self.details.fetch.as_ref().map(|f| f.picture);
        if offered == Some(picture) && fetching != offered {
            self.details.fetch = Some(Fetch {
                picture,
                bytes: Vec::new(),
                request: None,
            });
        }
    }

    /// Answer one request and send the next one. `mine` holds the picture from
    /// the last [`Session::sync_details`]. Hold back during a call.
    pub fn pump_pictures(&mut self, mine: Option<&[u8]>, until: Instant) -> io::Result<bool> {
        if !self.supports_details() {
            return Ok(false);
        }
        let answer = self.details.answer(mine, Instant::now());
        let mut wrote = false;
        for (id, packet) in answer.into_iter().chain(self.details.ask()) {
            self.write(Frame::Details { id, packet }, self.pending.limit(until))?;
            wrote = true;
        }
        Ok(wrote)
    }

    pub(super) fn receive_details(&mut self, id: u128, packet: Packet) -> io::Result<Event> {
        if !self.supports_details() {
            return Err(invalid());
        }
        let event = self.details.receive(id, packet, Instant::now())?;
        Ok(Event::Profile(event))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn details(picture: Option<PictureId>) -> Details {
        let name = "North".into();
        Details { name, picture }
    }

    fn offer(bytes: &[u8]) -> PictureId {
        PictureId {
            digest: digest(bytes),
            size: bytes.len() as u32,
        }
    }

    /// The friend offers a picture and this side starts to fetch it.
    fn fetching(picture: PictureId) -> Shared {
        let mut shared = Shared::default();
        let packet = Packet::Details(details(Some(picture)));
        let event = shared.receive(0, packet, Instant::now()).unwrap();
        assert_eq!(event, ProfileEvent::Changed);
        shared.fetch = Some(Fetch {
            picture,
            bytes: Vec::new(),
            request: None,
        });
        shared
    }

    fn sharing(bytes: &[u8]) -> Shared {
        Shared {
            sent: Some(details(Some(offer(bytes)))),
            ..Shared::default()
        }
    }

    #[test]
    fn a_picture_arrives_in_order_and_only_once() {
        let bytes: Vec<u8> = (0..PIECE_BYTES * 2 + 5).map(|i| (i * 7) as u8).collect();
        let picture = offer(&bytes);
        let (mut here, mut there) = (fetching(picture), sharing(&bytes));
        let now = Instant::now();
        let mut rounds = 0;
        let done = loop {
            rounds += 1;
            let (id, want) = here.ask().unwrap();
            assert!(here.ask().is_none(), "one request at a time");
            assert_eq!(there.receive(id, want, now).unwrap(), ProfileEvent::Pending);
            let (id, piece) = there.answer(Some(&bytes), now).unwrap();
            assert!(there.answer(Some(&bytes), now).is_none());
            match here.receive(id, piece, now).unwrap() {
                ProfileEvent::Pending => {}
                event => break event,
            }
        };
        assert_eq!((rounds, done), (3, ProfileEvent::Picture(picture, bytes)));
        assert!(here.ask().is_none() && here.fetch.is_none());
    }

    #[test]
    fn a_change_during_a_transfer_drops_the_old_picture() {
        let (old, new) = (vec![1; 40_000], vec![2; 100]);
        let mut here = fetching(offer(&old));
        let now = Instant::now();
        let (id, _) = here.ask().unwrap();
        let packet = Packet::Details(details(Some(offer(&new))));
        here.receive(0, packet, now).unwrap();
        assert!(here.fetch.is_none());
        here.fetch = Some(Fetch {
            picture: offer(&new),
            bytes: Vec::new(),
            request: None,
        });
        assert!(here.ask().is_none(), "the old answer is still on its way");
        let piece = Packet::Piece(vec![1; PIECE_BYTES]);
        assert_eq!(here.receive(id, piece, now).unwrap(), ProfileEvent::Pending);
        let (id, _) = here.ask().unwrap();
        let event = here.receive(id, Packet::Piece(new.clone()), now).unwrap();
        assert_eq!(event, ProfileEvent::Picture(offer(&new), new));
    }

    #[test]
    fn withdrawn_or_wrong_pictures_are_never_shown() {
        let bytes = vec![5; 100];
        let now = Instant::now();
        // The same number of other bytes, and an empty answer.
        for piece in [vec![6; 100], Vec::new()] {
            let mut here = fetching(offer(&bytes));
            let (id, _) = here.ask().unwrap();
            let event = here.receive(id, Packet::Piece(piece), now).unwrap();
            assert_eq!(event, ProfileEvent::Unavailable(offer(&bytes)));
        }
        // The owner withdrew it, replaced it, or was asked beyond its end.
        let want = |digest, offset| Packet::Want { digest, offset };
        let current = offer(&bytes).digest;
        for (mine, digest, offset) in [
            (None, current, 0),
            (Some(&bytes[..]), [0; 32], 0),
            (Some(&bytes[..99]), current, 0),
            (Some(&bytes[..]), current, 100),
            (Some(&bytes[..]), current, u32::MAX),
        ] {
            let mut there = sharing(&bytes);
            there.receive(1, want(digest, offset), now).unwrap();
            let (_, packet) = there.answer(mine, now).unwrap();
            assert_eq!(packet, Packet::Piece(Vec::new()));
        }
    }

    #[test]
    fn unrequested_wrongly_sized_or_flooding_packets_end_the_session() {
        let bytes = vec![5; PIECE_BYTES + 1];
        let now = Instant::now();
        let mut here = fetching(offer(&bytes));
        assert!(here.receive(1, Packet::Piece(vec![5]), now).is_err());
        for (skip, size) in [(0, PIECE_BYTES - 1), (0, 1), (1, PIECE_BYTES)] {
            let mut here = fetching(offer(&bytes));
            let (id, _) = here.ask().unwrap();
            let packet = Packet::Piece(vec![5; size]);
            assert!(here.receive(id + skip, packet, now).is_err());
        }
        let mut there = sharing(&bytes);
        let want = || Packet::Want {
            digest: offer(&bytes).digest,
            offset: 0,
        };
        there.receive(1, want(), now).unwrap();
        assert!(there.receive(2, want(), now).is_err());
        let mut flooded = Shared::default();
        let mut change = || flooded.receive(0, Packet::Details(details(None)), now);
        assert!((0..8).all(|_| change().is_ok()) && change().is_err());
    }

    #[test]
    fn one_friend_cannot_use_up_the_upload() {
        let bytes = vec![5; PIECE_BYTES];
        let mut there = sharing(&bytes);
        let now = Instant::now();
        let mut sent = |now| {
            let digest = offer(&bytes).digest;
            let packet = Packet::Want { digest, offset: 0 };
            there.receive(1, packet, now).unwrap();
            match there.answer(Some(&bytes), now).unwrap().1 {
                Packet::Piece(piece) => piece.len(),
                _ => unreachable!(),
            }
        };
        let total: usize = (0..300).map(|_| sent(now)).sum();
        assert_eq!(total, SERVED_BYTES);
        assert_eq!(sent(now + SERVED_WINDOW), PIECE_BYTES);
    }
}
