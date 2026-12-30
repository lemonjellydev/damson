//! Pairing and message exchange over authenticated connections.
//!
//! Use [`pairing`] to establish an in-memory contact with a temporary
//! invitation. Use [`Session::reconnect`] or [`Session::reconnect_relayed`]
//! for saved profiles and [`Session::open`] for prearranged certificates.
//!
//! Use a separate worker for each connection. Dispatch work only after
//! authentication. Keep the same profile store for the entire session.

mod bulk;
mod details;
mod files;
pub mod pairing;
mod route;
mod social;
mod status;
mod stream;
pub use route::Rendezvous;
mod tls;
pub mod voice;

pub use bulk::Bulk;
pub use details::{ProfileEvent, digest};
pub use files::{FileConfirmationError, FileEvent, FileId};
pub use social::SocialEvent;
pub use stream::RelayStream;

pub use rustls::pki_types::{CertificateDer, PrivateKeyDer};
pub use tls::{Identity, Role};

use damson_core::MAX_TEXT_BYTES;
use damson_core::history::{History, Key, QueuedText};
use damson_core::social::Reference;
use damson_core::{IncomingKey, MessageError, MessageKey, Outgoing, PeerId, frame::Frame, receive};
use std::collections::HashMap;
use std::io;
use std::net::TcpStream;
use std::time::Instant;

// Bound the number of unconfirmed attempts held per live connection.
// Pending attempts retain no text. Limit their combined payload to one
// maximum message so both writers return to reading between large sends.
const MAX_PENDING: usize = 64;

// Prefer normal stream shutdown while a recent receipt may still be buffered.
// A disconnect can leave the sender without another chance at a file receipt.
const RECEIPT_DRAIN: std::time::Duration = std::time::Duration::from_secs(2);

// A relayed reconnect includes two TLS handshakes and a readiness exchange.
const RELAY_RECONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

#[derive(Debug, PartialEq, Eq)]
pub enum SendError<E> {
    Closed,
    /// Read pending receipts before trying to send the same draft again.
    Busy,
    Randomness,
    /// Keep the submitted draft. Reconcile ambiguous storage errors using this key.
    Rejected(MessageKey, MessageError<E>),
    /// The insert succeeded. Do not retry the message on a new connection.
    Unconfirmed(MessageKey, io::ErrorKind),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// Read the current value from Session::peer_status. No history row or receipt.
    Status,
    /// A friend's name or picture. No history row or receipt.
    Profile(ProfileEvent),
    /// Reactions, read marks and typing. No history row of its own.
    Social(SocialEvent),
    File(FileEvent),
    Call(voice::CallEvent),
    Received {
        key: IncomingKey,
        is_new: bool,
    },
    Delivered(MessageKey),
    IgnoredReceipt,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReceiveError<E> {
    Closed(io::ErrorKind),
    Incoming(IncomingKey, MessageError<E>),
    /// The incoming message is already saved even if the receipt write failed.
    ReceiptLost {
        key: IncomingKey,
        is_new: bool,
        error: io::ErrorKind,
    },
    Confirmation(MessageKey, E),
}

struct Attempt {
    outgoing: Outgoing,
    deadline: Instant,
    bytes: usize,
}

struct Pending {
    peer: PeerId,
    attempts: HashMap<u128, Attempt>,
    reading: Option<Instant>,
    last_receipt: Option<Instant>,
}

impl Pending {
    fn new(peer: PeerId) -> Self {
        Self {
            peer,
            attempts: HashMap::new(),
            reading: None,
            last_receipt: None,
        }
    }

    fn limit(&self, deadline: Instant) -> Instant {
        self.attempts
            .values()
            .map(|a| a.deadline)
            .chain(self.reading)
            .fold(deadline, Instant::min)
    }

    fn expired(&self) -> bool {
        let now = Instant::now();
        self.reading.is_some_and(|t| now >= t) || self.attempts.values().any(|a| now >= a.deadline)
    }

    fn start<E>(
        &mut self,
        id: u128,
        text: &str,
        deadline: Instant,
        insert: impl FnOnce(MessageKey, &str) -> Result<bool, E>,
    ) -> Result<MessageKey, SendError<E>> {
        let outstanding: usize = self.attempts.values().map(|a| a.bytes).sum();
        if self.attempts.len() >= MAX_PENDING
            || (text.len() <= MAX_TEXT_BYTES && outstanding + text.len() > MAX_TEXT_BYTES)
        {
            return Err(SendError::Busy);
        }
        let key = MessageKey {
            recipient: self.peer,
            message: id,
        };
        if self.attempts.contains_key(&id) {
            return Err(SendError::Rejected(key, MessageError::IdConflict));
        }
        let attempt =
            Outgoing::start(key, text, insert).map_err(|e| SendError::Rejected(key, e))?;
        self.attempts.insert(
            id,
            Attempt {
                outgoing: attempt,
                deadline,
                bytes: text.len(),
            },
        );
        Ok(key)
    }

    fn confirm<E>(
        &mut self,
        id: u128,
        save: impl FnOnce(MessageKey) -> Result<(), E>,
    ) -> Result<Event, ReceiveError<E>> {
        let Some(attempt) = self.attempts.get_mut(&id) else {
            return Ok(Event::IgnoredReceipt);
        };
        let key = MessageKey {
            recipient: self.peer,
            message: id,
        };
        if !attempt
            .outgoing
            .confirm(self.peer, id, save)
            .map_err(|e| ReceiveError::Confirmation(key, e))?
        {
            return Ok(Event::IgnoredReceipt);
        }
        self.attempts.remove(&id);
        Ok(Event::Delivered(key))
    }
}

/// Load these three fields together from one trusted contact record.
/// The connection address and public display name cannot supply any of them.
#[derive(Clone, Copy)]
pub struct SavedPeer<'a> {
    pub peer: PeerId,
    pub public_key: &'a [u8],
    pub rendezvous: &'a [u8; 32],
}

/// A new connection always starts with an empty set of pending sends.
/// Start retries only from the active pairing's outbox. Never import receipts.
/// Call `finish` on disconnect or any closed-session error, including a failed
/// frame or receipt write. If one send expires the entire connection closes.
/// This includes receipts queued but not processed by their deadline.
#[must_use = "finish the session to resolve outstanding sends"]
pub struct Session {
    link: Option<tls::Link>,
    pending: Pending,
    decoder: damson_core::frame::Decoder,
    files: Option<files::Files>,
    calls: Option<voice::Calls>,
    status: status::Status,
    details: details::Shared,
    social: social::Social,
    others: Bulk,
}

impl Session {
    /// Supply the peer ID and exact certificate together from the trusted profile.
    /// The socket must be connected and both addresses must be loopback.
    pub fn open(
        stream: TcpStream,
        role: Role,
        identity: &Identity,
        peer: PeerId,
        expected: &CertificateDer<'_>,
        deadline: Instant,
    ) -> io::Result<Self> {
        let link = tls::Link::open(stream, role, identity, expected, deadline)
            .map_err(|e| io::Error::from(e.kind()))?;
        Ok(Self {
            link: Some(link),
            pending: Pending::new(peer),
            decoder: Default::default(),
            files: None,
            calls: None,
            status: Default::default(),
            details: Default::default(),
            social: Default::default(),
            others: Default::default(),
        })
    }

    /// Reconnect two saved profiles on an already connected loopback stream.
    /// Load the peer ID, public key and rendezvous secret together from
    /// the authenticated contact record. This never enrolls a new contact.
    /// The earlier of the supplied deadline and five seconds bounds setup.
    pub fn reconnect(
        stream: TcpStream,
        role: Role,
        identity: &Identity,
        peer: PeerId,
        expected: &[u8],
        rendezvous: &[u8; 32],
        deadline: Instant,
    ) -> io::Result<Self> {
        let deadline = deadline.min(Instant::now() + pairing::REQUEST_TIMEOUT);
        let link = tls::Link::reconnect(stream, role, identity, expected, rendezvous, deadline)
            .map_err(|e| io::Error::from(e.kind()))?;
        Self::ready(link, role, peer, deadline)
    }

    /// Resume an authorized friendship on an independently approved relay
    /// route. Check permission before calling and again before using the
    /// returned session. Keep the stream's interrupt handle to cancel setup.
    /// The caller must enforce the same route policy as for invitations.
    /// A fresh challenge binds the listener's offer to this connection.
    /// Allow up to five seconds for the outer handshake and twelve seconds
    /// total. An earlier caller deadline always wins.
    pub fn reconnect_relayed(
        stream: impl RelayStream,
        route: pairing::RelayRoute,
        role: Role,
        identity: &Identity,
        saved: SavedPeer<'_>,
        deadline: Instant,
    ) -> io::Result<Self> {
        if !route.valid() || route != stream.route() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let deadline = deadline.min(Instant::now() + RELAY_RECONNECT_TIMEOUT);
        let link = tls::Link::reconnect(
            stream::Wire::Relay(Box::new(stream)),
            role,
            identity,
            saved.public_key,
            saved.rendezvous,
            deadline,
        )
        .map_err(|e| io::Error::from(e.kind()))?;
        Self::ready(link, role, saved.peer, deadline)
    }

    fn write(&mut self, frame: Frame, deadline: Instant) -> io::Result<()> {
        let mut bytes = Vec::new();
        let result = frame.write_to(&mut bytes).and_then(|()| {
            let link = self.link.as_mut().ok_or(io::ErrorKind::NotConnected)?;
            link.write(&bytes, deadline)
        });
        if let Err(e) = &result {
            if e.kind() == io::ErrorKind::TimedOut {
                self.expire_link();
            } else {
                self.link.take();
            }
        } else if matches!(
            frame,
            Frame::Receipt { .. }
                | Frame::File {
                    packet: damson_core::file::Packet::Saved,
                    ..
                }
        ) {
            self.pending.last_receipt = Some(Instant::now());
        }
        result
    }

    /// Save before sending. On success, the message is still awaiting a receipt.
    /// Keep a copy of the draft until its insert succeeds. Drive reads and
    /// bound storage operations separately.
    /// The earliest outstanding deadline limits all subsequent network I/O.
    pub fn send<H: History>(
        &mut self,
        text: String,
        deadline: Instant,
        store: &mut H,
    ) -> Result<MessageKey, SendError<H::Error>> {
        let limit = self.pending.limit(deadline);
        if self.link.is_none() || Instant::now() >= limit {
            self.close_after_failure();
            return Err(SendError::Closed);
        }
        let mut bytes = [0; 16];
        aws_lc_rs::rand::fill(&mut bytes).map_err(|_| SendError::Randomness)?;
        let id = u128::from_be_bytes(bytes);
        let key = self
            .pending
            .start(id, &text, deadline, |k, t| store.insert_outgoing(k, t))?;
        if let Err(e) = self.write(Frame::Message { id, text }, limit) {
            return Err(SendError::Unconfirmed(key, e.kind()));
        }
        Ok(key)
    }

    /// Send one authenticated outbox item to the same saved profile. The
    /// caller reloads it under the current pairing immediately before use.
    /// Keep a single queued text in flight to preserve order across reconnects.
    /// Only a new receipt on this connection can complete the attempt.
    pub fn send_queued(&mut self, item: QueuedText, deadline: Instant) -> io::Result<()> {
        let key = item.key();
        if self.files.is_none() || key.recipient != self.pending.peer {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let limit = self.pending.limit(deadline);
        if self.link.is_none() || Instant::now() >= limit {
            self.close_after_failure();
            return Err(io::ErrorKind::TimedOut.into());
        }
        if !self.pending.attempts.is_empty() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let answers = item.answers();
        let (outgoing, text) = item.into_attempt();
        let id = key.message;
        self.pending.attempts.insert(
            id,
            Attempt {
                outgoing,
                deadline,
                bytes: text.len(),
            },
        );
        let frame = self.text_frame(id, text, answers);
        self.social.text_sent();
        self.write(frame, limit)
    }

    /// An older version receives a reply as a text alone.
    fn text_frame(&self, id: u128, text: String, answers: Option<Key>) -> Frame {
        match answers.filter(|_| self.supports_social()) {
            Some(key) => Frame::Reply {
                id,
                to: Reference::to(key),
                text,
            },
            None => Frame::Message { id, text },
        }
    }

    /// When going offline, interrupt a link with unconfirmed texts unless
    /// a recent receipt needs to drain. The whole stream drains in that case,
    /// so a pending text may also reach the peer. Neither outcome confirms it.
    /// Call [`Self::finish`] to recover unresolved keys before retrying.
    pub fn disconnect_pending(&mut self) {
        if !self.pending.attempts.is_empty() {
            self.expire_link();
        }
    }

    /// Stop a revoked contact's relay writes, including recent receipts.
    /// This cannot recall data already sent. Use [`Self::finish`] to recover
    /// the IDs of any texts still awaiting confirmation.
    pub fn interrupt(&mut self) {
        if let Some(link) = self.link.take() {
            link.interrupt_relay();
        }
    }

    // Never extend a read or receipt deadline. Normal stream shutdown gives a
    // recently written receipt a chance to drain without reusing the link.
    fn expire_link(&mut self) {
        if self
            .pending
            .last_receipt
            .is_some_and(|sent| sent.elapsed() < RECEIPT_DRAIN)
        {
            self.link.take();
        } else {
            self.interrupt();
        }
    }

    fn close_after_failure(&mut self) {
        if self.pending.expired() {
            self.expire_link();
        } else {
            self.link.take();
        }
    }

    fn check_pending(&mut self) -> io::Result<()> {
        if self.pending.expired() {
            self.expire_link();
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    /// Wait until a future instant for buffered plaintext, socket activity or EOF.
    /// An expired wait skips the socket check. A quiet interval returns false
    /// and leaves the session available for outgoing messages. On true, call
    /// `next_event` with a separate deadline for a complete frame. Allow time
    /// for TLS control records that can wake this wait without carrying a frame.
    /// Expiring a pending send or an I/O error closes the session.
    pub fn wait_readable(&mut self, until: Instant) -> io::Result<bool> {
        let limit = self.pending.limit(until);
        let link = self.link.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        let result = link.wait_readable(limit);
        self.check_pending()?;
        result.map_err(|e| {
            self.link.take();
            io::Error::from(e.kind())
        })
    }

    /// Poll without sleeping. A positive result can also indicate a closed
    /// socket. Read one event with its own deadline to distinguish these.
    pub fn readable_now(&mut self) -> io::Result<bool> {
        self.check_pending()?;
        let link = self.link.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        Ok(!link.waiting())
    }

    /// Read at most one event from available input. A partial TLS record or
    /// frame stays with this session. Poll again even when the stream goes
    /// quiet so the initial absolute deadline can expire. A quiet connection
    /// with no frame in progress does not start a deadline.
    ///
    /// Disk writes and outgoing replies still run on the calling thread.
    pub fn poll_event<H: History>(
        &mut self,
        deadline: Instant,
        store: &mut H,
    ) -> Result<Option<Event>, ReceiveError<H::Error>> {
        if !self
            .readable_now()
            .map_err(|e| ReceiveError::Closed(e.kind()))?
        {
            return Ok(None);
        }
        let limit = self.pending.limit(deadline);
        let link = self
            .link
            .as_mut()
            .ok_or(ReceiveError::Closed(io::ErrorKind::NotConnected))?;
        let frame = link.poll_frame(&mut self.decoder, limit).map_err(|e| {
            self.close_after_failure();
            ReceiveError::Closed(e.kind())
        })?;
        match frame {
            None => {
                let record = self
                    .link
                    .as_mut()
                    .and_then(|link| link.partial_record(deadline));
                self.pending.reading =
                    (self.decoder.started() || record.is_some()).then_some(limit);
                Ok(None)
            }
            Some(frame) => self.handle_frame(frame, limit, deadline, store).map(Some),
        }
    }

    /// Read one event. Use the same profile store as for sends. A failed
    /// incoming write produces no receipt. The session closes after any I/O
    /// failure, including a partial frame or a deadline without a response.
    /// A failed receipt write can leave later receipts in the stream unread.
    pub fn next_event<H: History>(
        &mut self,
        deadline: Instant,
        store: &mut H,
    ) -> Result<Event, ReceiveError<H::Error>> {
        let limit = self.pending.limit(deadline);
        let link = self
            .link
            .as_mut()
            .ok_or(ReceiveError::Closed(io::ErrorKind::NotConnected))?;
        let frame = link
            .read(limit, |mut r| self.decoder.read(&mut r))
            .map_err(|e| {
                self.close_after_failure();
                ReceiveError::Closed(e.kind())
            })?;
        self.handle_frame(frame, limit, deadline, store)
    }

    fn handle_frame<H: History>(
        &mut self,
        frame: Frame,
        limit: Instant,
        deadline: Instant,
        store: &mut H,
    ) -> Result<Event, ReceiveError<H::Error>> {
        // The completed frame's limit still governs its reply. A following
        // record has its own budget even if both arrived in the same read.
        self.pending.reading = self
            .link
            .as_mut()
            .and_then(|link| link.partial_record(deadline));
        match frame {
            Frame::Status(value) => {
                if !self.uses_v2() || !self.status.receive(value, Instant::now()) {
                    self.close_after_failure();
                    return Err(ReceiveError::Closed(io::ErrorKind::InvalidData));
                }
                Ok(Event::Status)
            }
            Frame::Details { id, packet } => self.receive_details(id, packet).map_err(|e| {
                self.close_after_failure();
                ReceiveError::Closed(e.kind())
            }),
            Frame::Social { id, packet } => self.receive_social(id, packet).map_err(|e| {
                self.close_after_failure();
                ReceiveError::Closed(e.kind())
            }),
            Frame::Call { id, packet } => self
                .receive_voice(id, packet, limit)
                .map(Event::Call)
                .map_err(|e| {
                    self.close_after_failure();
                    ReceiveError::Closed(e.kind())
                }),
            Frame::File { id, packet } => self
                .receive_packet(id, packet, limit)
                .map(Event::File)
                .map_err(|e| {
                    self.close_after_failure();
                    ReceiveError::Closed(e.kind())
                }),
            Frame::Receipt { id } => self.pending.confirm(id, |key| store.save_confirmation(key)),
            Frame::Message { id, text } => self.receive_text(id, &text, None, limit, store),
            Frame::Reply { id, to, text } => {
                if !self.supports_social() {
                    self.close_after_failure();
                    return Err(ReceiveError::Closed(io::ErrorKind::InvalidData));
                }
                let answers = to.from_peer(self.pending.peer);
                self.receive_text(id, &text, Some(answers), limit, store)
            }
        }
    }

    fn receive_text<H: History>(
        &mut self,
        id: u128,
        text: &str,
        answers: Option<Key>,
        limit: Instant,
        store: &mut H,
    ) -> Result<Event, ReceiveError<H::Error>> {
        let sender = self.pending.peer;
        let key = IncomingKey {
            sender,
            message: id,
        };
        let saved = receive(sender, id, text, |k, t| match answers {
            Some(answers) => store.insert_reply(k, t, answers),
            None => store.insert_incoming(k, t),
        })
        .map_err(|e| ReceiveError::Incoming(key, e))?;
        self.social.text_arrived();
        if let Err(e) = self.write(Frame::Receipt { id: saved.receipt }, limit) {
            return Err(ReceiveError::ReceiptLost {
                key,
                is_new: saved.is_new,
                error: e.kind(),
            });
        }
        Ok(Event::Received {
            key,
            is_new: saved.is_new,
        })
    }

    /// Return the keys to mark unconfirmed after disconnect. Reload any
    /// ambiguous confirmation from storage before changing a displayed status.
    pub fn finish(self) -> impl Iterator<Item = MessageKey> {
        let peer = self.pending.peer;
        self.pending
            .attempts
            .into_keys()
            .map(move |message| MessageKey {
                recipient: peer,
                message,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener};
    use std::time::Duration;

    pub(crate) fn profile(name: &str) -> Identity {
        use aws_lc_rs::signature::{ML_DSA_65_SIGNING, PqdsaKeyPair};
        let pair = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).unwrap();
        let data = pair.to_pkcs8v1().unwrap();
        Identity::from_pkcs8(data.as_ref(), name).unwrap()
    }

    pub(crate) fn streams() -> io::Result<(TcpStream, TcpStream)> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let client = TcpStream::connect_timeout(&listener.local_addr()?, Duration::from_secs(2))?;
        Ok((listener.accept()?.0, client))
    }

    fn start(pending: &mut Pending, id: u128, deadline: Instant) -> MessageKey {
        pending
            .start(id, "hello", deadline, |_, _| Ok::<_, ()>(true))
            .unwrap()
    }

    #[test]
    fn only_a_current_attempt_can_be_confirmed_once() {
        let peer = PeerId(7);
        let mut pending = Pending::new(peer);
        let key = start(&mut pending, 1, Instant::now());
        let unexpected = |_| -> Result<(), ()> { panic!("unexpected write") };
        assert_eq!(pending.confirm(2, unexpected), Ok(Event::IgnoredReceipt));
        assert_eq!(
            Pending::new(peer).confirm(1, unexpected),
            Ok(Event::IgnoredReceipt)
        );
        assert_eq!(
            pending.confirm(1, |k| {
                assert_eq!(k, key);
                Ok::<_, ()>(())
            }),
            Ok(Event::Delivered(key))
        );
        assert_eq!(pending.confirm(1, unexpected), Ok(Event::IgnoredReceipt));
        assert!(pending.attempts.is_empty());
    }

    #[test]
    fn committed_sends_survive_collisions_and_uncertain_confirmations() {
        let mut pending = Pending::new(PeerId(7));
        let now = Instant::now();
        let key = start(&mut pending, 2, now);
        assert_eq!(
            pending.start(2, "new", now, |_, _| -> Result<bool, ()> {
                panic!("duplicate")
            }),
            Err(SendError::Rejected(key, MessageError::IdConflict))
        );
        assert_eq!(
            pending.confirm(2, |_| Err("storage")),
            Err(ReceiveError::Confirmation(key, "storage"))
        );
        assert_eq!(
            pending.attempts[&2].outgoing.status(),
            damson_core::Delivery::Unconfirmed
        );
        assert_eq!(
            pending.confirm(2, |_| Ok::<_, ()>(())),
            Ok(Event::Delivered(key))
        );
    }

    #[test]
    fn large_messages_require_draining_receipts_between_sends() {
        let mut pending = Pending::new(PeerId(7));
        let deadline = Instant::now();
        let body = "x".repeat(MAX_TEXT_BYTES);
        pending
            .start(1, &body, deadline, |_, _| Ok::<_, ()>(true))
            .unwrap();
        assert_eq!(
            pending.start(2, "a", deadline, |_, _| -> Result<bool, ()> {
                panic!("busy")
            }),
            Err(SendError::Busy)
        );
        pending.confirm(1, |_| Ok::<_, ()>(())).unwrap();
        pending
            .start(2, &body, deadline, |_, _| Ok::<_, ()>(true))
            .unwrap();
    }

    #[test]
    fn bound_pending_work_and_preserve_the_earliest_deadline() {
        let mut pending = Pending::new(PeerId(7));
        let first = Instant::now() + Duration::from_secs(5);
        let later = first + Duration::from_secs(5);
        assert!(
            pending
                .start(0, "test", first, |_, _| Err("storage"))
                .is_err()
        );
        assert!(pending.attempts.is_empty());
        start(&mut pending, 0, first);
        for id in 1..MAX_PENDING {
            start(&mut pending, id as u128, later);
        }
        assert_eq!(pending.limit(later), first);
        assert_eq!(
            pending.start(100, "hello", later, |_, _| -> Result<bool, ()> {
                panic!("full")
            }),
            Err(SendError::Busy)
        );
        pending.confirm(0, |_| Ok::<_, ()>(())).unwrap();
        assert_eq!(pending.limit(later), later);
        start(&mut pending, 100, later);
    }
}
