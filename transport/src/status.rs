//! A status belongs to one authenticated session. Dropping that session
//! discards the peer's last update and the local send deadline.
use super::{Frame, Session};
use damson_core::frame::valid_status;
use std::io;
use std::time::{Duration, Instant};

const OUTGOING_INTERVAL: Duration = Duration::from_secs(1);
// Allow updates delivered together after a short network stall.
const BURST: u8 = 8;
const WINDOW: Duration = Duration::from_secs(4);

/// Limits how often a friend can change something in one session.
#[derive(Default)]
pub(super) struct Burst {
    end: Option<Instant>,
    received: u8,
}

impl Burst {
    pub(super) fn admit(&mut self, now: Instant) -> bool {
        if self.end.is_none_or(|end| now >= end) {
            (self.end, self.received) = (Some(now + WINDOW), 0);
        }
        self.received = self.received.saturating_add(1);
        self.received <= BURST
    }
}

#[derive(Default)]
pub(super) struct Status {
    peer: String,
    sent: String,
    next: Option<Instant>,
    burst: Burst,
}

impl Status {
    pub(super) fn receive(&mut self, value: String, now: Instant) -> bool {
        let admitted = self.burst.admit(now);
        if admitted {
            self.peer = value;
        }
        admitted
    }
}

impl Session {
    pub(super) fn uses_v2(&self) -> bool {
        self.link
            .as_ref()
            .is_some_and(|link| link.protocol != crate::tls::Protocol::Basic)
    }

    /// The peer's status is empty until this session receives an update.
    pub fn peer_status(&self) -> &str {
        if self.uses_v2() {
            &self.status.peer
        } else {
            ""
        }
    }

    /// Call with the current saved value on each dispatch pass. Changes
    /// within one second coalesce. Older peers receive no status frames.
    /// Returns true only when this call wrote a frame.
    pub fn sync_status(&mut self, value: &str, until: Instant) -> io::Result<bool> {
        if !self.uses_v2()
            || self.status.sent == value
            || self.status.next.is_some_and(|at| Instant::now() < at)
        {
            return Ok(false);
        }
        if !valid_status(value) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.write(Frame::Status(value.to_owned()), self.pending.limit(until))?;
        self.status.sent.clear();
        self.status.sent.push_str(value);
        self.status.next = Some(Instant::now() + OUTGOING_INTERVAL);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_updates_count_even_when_the_value_is_unchanged() {
        let start = Instant::now();
        let mut status = Status::default();
        for _ in 0..BURST {
            assert!(status.receive("Here".to_owned(), start));
        }
        assert!(!status.receive(String::new(), start + WINDOW - Duration::from_millis(1)));
        assert_eq!(status.peer, "Here");
        assert!(status.receive(String::new(), start + WINDOW));
        assert!(status.peer.is_empty());
    }
}
