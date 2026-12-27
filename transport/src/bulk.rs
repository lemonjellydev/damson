//! Limits what files and pictures put on the uplink ahead of a voice block.
//! Everything in transit delays voice, whichever chat it belongs to.
use super::Session;
use std::time::{Duration, Instant};

/// The files and pictures that currently use the uplink.
#[derive(Clone, Copy, Default)]
pub struct Bulk {
    senders: u32,
    sent_at: Option<Instant>,
    pub(crate) pause: Option<Duration>,
}

impl Bulk {
    pub(crate) fn sender(waiting: bool, sent_at: Option<Instant>, pace: &Pace) -> Self {
        Self {
            senders: waiting.into(),
            sent_at,
            pause: waiting.then(|| pace.pause(Instant::now())),
        }
    }

    pub fn join(self, other: Self) -> Self {
        Self {
            senders: self.senders + other.senders,
            sent_at: self.sent_at.max(other.sent_at),
            // One quick path shows that the shared uplink has room. The others
            // may be slow for reasons of their own.
            pause: [self.pause, other.pause].into_iter().flatten().min(),
        }
    }

    /// Whether one of these senders may add a chunk during a call. Senders
    /// share the window and take turns. Each keeps a window of at least one
    /// chunk, so a peer that confirms nothing can only hold up its own sender.
    pub(crate) fn admits(self, unconfirmed: u64, own: Option<Instant>, now: Instant) -> bool {
        let senders = self.senders.max(1);
        let pause = self.pause.unwrap_or(Session::CALL_FILE_INTERVAL);
        let waited = |since: Option<Instant>, turns| {
            since.is_none_or(|at| now.saturating_duration_since(at) >= pause * turns)
        };
        unconfirmed < (Session::CALL_FILE_CHUNKS / u64::from(senders)).max(1)
            && waited(self.sent_at, 1)
            && waited(own, senders)
    }
}

/// Finds the pause that a line needs between chunks. A confirmation that takes
/// longer than the quickest one has waited behind other data, and a voice
/// block waits there as well.
#[derive(Default)]
pub(crate) struct Pace {
    quickest: Option<Duration>,
    /// How much of `CALL_FILE_INTERVAL` this line doesn't need.
    saved: Duration,
    /// When a chunk was sent, and how many confirmations include its own.
    timed: Option<(u64, Instant)>,
}

impl Pace {
    const SHORTEST: Duration = Duration::from_millis(5);
    const STEP: Duration = Duration::from_millis(5);
    /// Variation of confirmations that doesn't mean a queue.
    const SLACK: Duration = Duration::from_millis(15);

    pub(crate) fn sent(&mut self, unconfirmed: u64, now: Instant) {
        self.timed.get_or_insert((unconfirmed, now));
    }

    pub(crate) fn confirmed(&mut self, now: Instant) {
        let Some((left, at)) = &mut self.timed else {
            return;
        };
        *left -= 1;
        if *left > 0 {
            return;
        }
        let took = now.saturating_duration_since(*at);
        self.timed = None;
        let quickest = self.quickest.map_or(took, |q| q.min(took));
        self.quickest = Some(quickest);
        self.saved = if took > quickest + Self::SLACK {
            Duration::ZERO
        } else {
            (self.saved + Self::STEP).min(Session::CALL_FILE_INTERVAL - Self::SHORTEST)
        };
    }

    /// The peer won't confirm what was sent so far.
    pub(crate) fn forget(&mut self) {
        self.timed = None;
    }

    fn pause(&self, now: Instant) -> Duration {
        // Don't wait for a late confirmation to learn that it is late.
        let late = self
            .timed
            .zip(self.quickest)
            .is_some_and(|((_, at), q)| now.saturating_duration_since(at) > q + Self::SLACK);
        match late {
            true => Session::CALL_FILE_INTERVAL,
            false => Session::CALL_FILE_INTERVAL - self.saved,
        }
    }
}

impl Session {
    /// What this session sends. Join it with other sessions for `share_uplink`.
    pub fn bulk(&self) -> Bulk {
        let file = self.files.as_ref().map(|f| f.bulk());
        let picture = self.calls.as_ref().map(|c| c.bulk());
        file.unwrap_or_default().join(picture.unwrap_or_default())
    }

    /// Set what all other sessions send. It counts only during a call.
    pub fn share_uplink(&mut self, others: Bulk) {
        self.others = others;
    }

    pub(crate) fn uplink(&self) -> Bulk {
        self.bulk().join(self.others)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn senders_share_the_window_and_take_turns() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let new = Pace::default();
        let one = Bulk::sender(true, Some(start), &new);
        assert!(!one.admits(0, Some(start), at(39)));
        assert!(one.admits(1, Some(start), at(40)));
        assert!(!one.admits(2, Some(start), at(1000)));

        // The other sender comes first, and then this one again.
        let two = one.join(Bulk::sender(true, None, &new));
        assert!(!two.admits(0, None, at(39)));
        assert!(two.admits(0, None, at(40)));
        assert!(!two.admits(0, Some(start), at(79)));
        assert!(two.admits(0, Some(start), at(80)));
        assert!(!two.admits(1, None, at(1000)));

        // A sender always keeps one chunk, however many there are.
        let many = (0..9).fold(one, |all, _| all.join(Bulk::sender(true, None, &new)));
        assert!(many.admits(0, None, at(40)));
        assert!(!many.admits(1, None, at(1000)));

        // One without anything left to send no longer takes a turn.
        let done = one.join(Bulk::sender(false, Some(at(10)), &new));
        assert!(!done.admits(1, Some(start), at(49)));
        assert!(done.admits(1, Some(start), at(50)));
    }

    #[test]
    fn the_pause_follows_the_confirmations() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut pace = Pace::default();
        let mut now = start;
        let mut after = |pace: &mut Pace, took| {
            pace.sent(1, now);
            now += ms(took);
            pace.confirmed(now);
            pace.pause(now)
        };
        assert_eq!(after(&mut pace, 50), ms(35));
        for _ in 0..9 {
            after(&mut pace, 65);
        }
        assert_eq!(after(&mut pace, 65), ms(5), "never without a pause");
        assert_eq!(
            after(&mut pace, 66),
            ms(40),
            "one slow confirmation is enough"
        );
        assert_eq!(after(&mut pace, 50), ms(35));

        // A quicker one becomes the measure for the next ones.
        assert_eq!(after(&mut pace, 20), ms(30));
        assert_eq!(after(&mut pace, 50), ms(40));
        assert_eq!(after(&mut pace, 20), ms(35));

        // A confirmation that is still missing counts as slow at once.
        let sent = now;
        pace.sent(1, sent);
        assert_eq!(pace.pause(sent + ms(35)), ms(35));
        assert_eq!(pace.pause(sent + ms(36)), ms(40));
        pace.forget();
        assert_eq!(pace.pause(sent + ms(999)), ms(35));
    }

    #[test]
    fn only_the_confirmation_of_the_timed_chunk_counts() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut pace = Pace::default();
        // Two chunks are on their way, and the second one is timed.
        pace.sent(2, at(0));
        pace.sent(2, at(10));
        pace.confirmed(at(20));
        assert_eq!(pace.quickest, None);
        pace.confirmed(at(50));
        assert_eq!(pace.quickest, Some(Duration::from_millis(50)));
        // Nothing is timed now, so this one says nothing.
        pace.confirmed(at(51));
        assert_eq!(pace.quickest, Some(Duration::from_millis(50)));
    }

    #[test]
    fn a_quick_path_shows_that_the_uplink_has_room() {
        let start = Instant::now();
        let mut quick = Pace::default();
        for _ in 0..9 {
            quick.sent(1, start);
            quick.confirmed(start);
        }
        let new = Pace::default();
        let at = |ms| start + Duration::from_millis(ms);
        let both = Bulk::sender(true, Some(start), &quick).join(Bulk::sender(true, None, &new));
        assert!(!both.admits(0, None, at(4)) && both.admits(0, None, at(5)));
        // One with nothing to send can't speak for the line.
        let idle = Bulk::sender(false, Some(start), &quick).join(Bulk::sender(true, None, &new));
        assert!(!idle.admits(0, None, at(39)) && idle.admits(0, None, at(40)));
    }
}
