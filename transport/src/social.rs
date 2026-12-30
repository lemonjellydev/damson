//! Reactions, read marks and typing during one authenticated session. The
//! caller stores reactions and read marks. Typing is never stored.
use super::{Event, Frame, Session, status::Burst};
use damson_core::MessageKey;
use damson_core::history::Key;
use damson_core::social::{Packet, Reference, Smileys};
use std::io;
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_secs(1);
/// Typing that goes on is repeated, so a lost end doesn't last.
const REPEAT: Duration = Duration::from_secs(4);
const SHOWN: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq, Eq)]
pub enum SocialEvent {
    /// Save it, then call [`Session::confirm_reaction`]. Without that the
    /// friend sends it again in a later session.
    Reaction(Key, Smileys),
    /// The friend saved what [`Session::send_reaction`] sent.
    Confirmed(Key, Smileys),
    /// The friend read this text and those before it.
    Read(MessageKey),
    /// Read the current value from [`Session::peer_typing`].
    Typing,
}

#[derive(Default)]
pub(super) struct Social {
    /// Sent and not confirmed. One at a time keeps the order.
    waiting: Option<(Reference, Smileys)>,
    /// Received and not confirmed.
    received: Option<(Reference, Smileys)>,
    read: Option<u128>,
    next_read: Option<Instant>,
    typing: Option<(bool, Instant)>,
    peer_typing: Option<Instant>,
    reads: Burst,
    typings: Burst,
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

impl Social {
    fn receive(
        &mut self,
        id: u128,
        packet: Packet,
        peer: damson_core::PeerId,
        now: Instant,
    ) -> io::Result<SocialEvent> {
        match packet {
            Packet::Reaction { own, smileys } => {
                let to = Reference { own, message: id };
                if self.received.replace((to, smileys)).is_some() {
                    return Err(invalid());
                }
                Ok(SocialEvent::Reaction(to.from_peer(peer), smileys.known()))
            }
            Packet::Reacted { own, smileys } => {
                // The answer repeats the reference as this side sent it.
                let to = Reference { own, message: id };
                if self.waiting.take() != Some((to, smileys)) {
                    return Err(invalid());
                }
                let own = !own;
                let to = Reference { own, message: id };
                Ok(SocialEvent::Confirmed(to.from_peer(peer), smileys))
            }
            Packet::Read => {
                if !self.reads.admit(now) {
                    return Err(invalid());
                }
                Ok(SocialEvent::Read(MessageKey {
                    recipient: peer,
                    message: id,
                }))
            }
            Packet::Typing(on) => {
                if !self.typings.admit(now) {
                    return Err(invalid());
                }
                self.peer_typing = on.then_some(now + SHOWN);
                Ok(SocialEvent::Typing)
            }
        }
    }

    fn typing_due(&self, on: bool, now: Instant) -> bool {
        match self.typing {
            None => on,
            Some((was, at)) => {
                let wait = if was != on { INTERVAL } else { REPEAT };
                (was != on || on) && now >= at + wait
            }
        }
    }

    /// The other side does the same as `text_arrived` with its state.
    pub(super) fn text_sent(&mut self) {
        if let Some((on, _)) = &mut self.typing {
            *on = false;
        }
    }

    /// A text that arrives is what the friend was typing.
    pub(super) fn text_arrived(&mut self) {
        self.peer_typing = None;
    }
}

impl Session {
    /// Older versions know neither replies nor reactions, read marks or typing.
    pub fn supports_social(&self) -> bool {
        self.supports_details()
    }

    /// Send all smileys of this user under one text. Returns false without
    /// sending while an earlier one waits for its confirmation.
    pub fn send_reaction(
        &mut self,
        key: Key,
        smileys: Smileys,
        until: Instant,
    ) -> io::Result<bool> {
        if !self.supports_social() || self.social.waiting.is_some() {
            return Ok(false);
        }
        let to = Reference::to(key);
        let (id, own) = (to.message, to.own);
        let packet = Packet::Reaction { own, smileys };
        self.write(Frame::Social { id, packet }, self.pending.limit(until))?;
        self.social.waiting = Some((to, smileys));
        Ok(true)
    }

    /// A sent reaction has no confirmation yet.
    pub fn awaits_reaction(&self) -> bool {
        self.social.waiting.is_some()
    }

    /// Call after the last [`SocialEvent::Reaction`] was saved.
    pub fn confirm_reaction(&mut self, until: Instant) -> io::Result<()> {
        let Some((to, smileys)) = self.social.received.take() else {
            return Ok(());
        };
        let (id, own) = (to.message, to.own);
        let packet = Packet::Reacted { own, smileys };
        self.write(Frame::Social { id, packet }, self.pending.limit(until))
    }

    /// Report the friend's last text that was read. Call on each dispatch
    /// pass, and only while the user shares it. Each session repeats it once.
    pub fn sync_read(&mut self, message: u128, until: Instant) -> io::Result<bool> {
        let now = Instant::now();
        if !self.supports_social()
            || self.social.read == Some(message)
            || self.social.next_read.is_some_and(|at| now < at)
        {
            return Ok(false);
        }
        let packet = Packet::Read;
        let id = message;
        self.write(Frame::Social { id, packet }, self.pending.limit(until))?;
        (self.social.read, self.social.next_read) = (Some(message), Some(now + INTERVAL));
        Ok(true)
    }

    /// Call on each dispatch pass. Changes within one second coalesce.
    pub fn sync_typing(&mut self, on: bool, until: Instant) -> io::Result<bool> {
        let now = Instant::now();
        if !self.supports_social() || !self.social.typing_due(on, now) {
            return Ok(false);
        }
        let packet = Packet::Typing(on);
        self.write(Frame::Social { id: 0, packet }, self.pending.limit(until))?;
        self.social.typing = Some((on, now));
        Ok(true)
    }

    /// Ends by itself if the friend stops reporting it.
    pub fn peer_typing(&self) -> bool {
        self.link.is_some()
            && self
                .social
                .peer_typing
                .is_some_and(|until| Instant::now() < until)
    }

    pub(super) fn receive_social(&mut self, id: u128, packet: Packet) -> io::Result<Event> {
        if !self.supports_social() {
            return Err(invalid());
        }
        let peer = self.pending.peer;
        self.social
            .receive(id, packet, peer, Instant::now())
            .map(Event::Social)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use damson_core::{IncomingKey, PeerId};

    const PEER: PeerId = PeerId(7);

    #[test]
    fn typing_is_repeated_and_ends_without_a_report() {
        let start = Instant::now();
        let mut social = Social::default();
        assert!(!social.typing_due(false, start) && social.typing_due(true, start));
        social.typing = Some((true, start));
        assert!(!social.typing_due(true, start + INTERVAL));
        assert!(social.typing_due(true, start + REPEAT));
        assert!(!social.typing_due(false, start + INTERVAL / 2));
        assert!(social.typing_due(false, start + INTERVAL));
        social.typing = Some((false, start));
        assert!(!social.typing_due(false, start + 9 * REPEAT));
        // After a text the friend shows nothing, so more typing is news.
        social.typing = Some((true, start));
        social.text_sent();
        assert!(!social.typing_due(false, start + INTERVAL));
        assert!(social.typing_due(true, start + INTERVAL));

        let on = Packet::Typing(true);
        social.receive(0, on, PEER, start).unwrap();
        assert_eq!(social.peer_typing, Some(start + SHOWN));
        const { assert!(SHOWN.as_secs() > 2 * REPEAT.as_secs()) };
        social.text_arrived();
        assert!(social.peer_typing.is_none());
        for _ in 0..7 {
            social.receive(0, on, PEER, start).unwrap();
        }
        assert!(social.receive(0, on, PEER, start).is_err());
        // Read marks have a limit of their own.
        for id in 0..8 {
            social.receive(id, Packet::Read, PEER, start).unwrap();
        }
        assert!(social.receive(9, Packet::Read, PEER, start).is_err());
    }

    #[test]
    fn one_reaction_at_a_time_and_only_its_own_answer() {
        let now = Instant::now();
        let smileys = Smileys(1 << 40 | 1);
        let reaction = |own| Packet::Reaction { own, smileys };
        let mut social = Social::default();
        let key = IncomingKey {
            sender: PEER,
            message: 5,
        };
        // What the friend wrote is incoming here. Unknown smileys are left out.
        let event = social.receive(5, reaction(true), PEER, now).unwrap();
        assert_eq!(event, SocialEvent::Reaction(Key::Incoming(key), Smileys(1)));
        // The answer names exactly what was received.
        assert_eq!(social.received.map(|(_, all)| all), Some(smileys));
        assert!(social.receive(6, reaction(true), PEER, now).is_err());

        let sent = Key::Outgoing(MessageKey {
            recipient: PEER,
            message: 5,
        });
        for (id, own, answer, right) in [
            (5, true, smileys, true),
            (6, true, smileys, false),
            (5, false, smileys, false),
            (5, true, Smileys(1), false),
        ] {
            let mut social = Social {
                waiting: Some((Reference::to(sent), smileys)),
                ..Default::default()
            };
            let packet = Packet::Reacted {
                own,
                smileys: answer,
            };
            let event = social.receive(id, packet, PEER, now);
            if right {
                assert_eq!(event.unwrap(), SocialEvent::Confirmed(sent, smileys));
            } else {
                assert!(event.is_err());
            }
            assert!(social.receive(id, packet, PEER, now).is_err());
        }
    }
}
