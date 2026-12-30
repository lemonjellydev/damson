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
    /// Least time between chunks while this line has a queue, otherwise zero.
    hold: Duration,
    /// Whether the previous confirmation showed a queue.
    queued: bool,
    /// Whether there has been a queue at all.
    tight: bool,
}

impl Pace {
    const SHORTEST: Duration = Duration::from_millis(5);
    const STEP: Duration = Duration::from_millis(5);
    /// Variation of confirmations that doesn't mean a queue.
    const SLACK: Duration = Duration::from_millis(15);
    /// A longer delay means a queue. The receiver drops voice that is 250 ms
    /// late, and a relay that limits its clients adds up to 100 ms by itself.
    const QUEUE: Duration = Duration::from_millis(100);
    /// After the first chunk. Every resynchronization costs about a second of
    /// speech, so find out carefully what the line can take.
    const FIRST_HOLD: Duration = Duration::from_millis(200);
    const LONGEST_HOLD: Duration = Duration::from_secs(2);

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
        let first = self.quickest.is_none();
        let mut quickest = self.quickest.map_or(took, |q| q.min(took));
        if took > quickest + Self::QUEUE && self.hold == Self::LONGEST_HOLD {
            // No chunk can still be queued after this pause. The route itself
            // has become slower.
            quickest = took;
        }
        self.quickest = Some(quickest);
        let queued = took > quickest + Self::QUEUE;
        self.hold = if queued {
            // A single late confirmation can have other reasons. After the
            // second one, wait until the queue had time to drain.
            let drain = match self.queued {
                true => (took - quickest) * 3,
                false => Duration::ZERO,
            };
            let longer = self.hold.max(Session::CALL_FILE_INTERVAL) * 2;
            longer.max(drain).min(Self::LONGEST_HOLD)
        } else if first {
            Self::FIRST_HOLD
        } else {
            let shorter = match self.tight {
                true => self.hold * 9 / 10,
                false => self.hold / 2,
            };
            Some(shorter)
                .filter(|hold| *hold > Session::CALL_FILE_INTERVAL)
                .unwrap_or_default()
        };
        self.queued = queued;
        self.tight |= queued;
        self.saved = if took > quickest + Self::SLACK {
            Duration::ZERO
        } else {
            (self.saved + Self::STEP).min(Session::CALL_FILE_INTERVAL - Self::SHORTEST)
        };
    }

    /// A line that has already confirmed chunks without a queue.
    #[cfg(test)]
    pub(crate) fn known() -> Self {
        Self {
            quickest: Some(Duration::from_secs(60)),
            ..Self::default()
        }
    }

    /// Whether voice on this line has room for another chunk ahead of it.
    pub(crate) fn has_room(
        &self,
        unconfirmed: u64,
        sent_at: Option<Instant>,
        now: Instant,
    ) -> bool {
        if unconfirmed > 0 {
            let known = self.quickest.is_some() && self.hold.is_zero();
            return known && !self.overdue(Self::QUEUE, now);
        }
        sent_at.is_none_or(|at| now.saturating_duration_since(at) >= self.hold)
    }

    /// Without a call the window is larger, and its queue disturbs nobody.
    pub(crate) fn release(&mut self) {
        self.hold = Duration::ZERO;
        self.queued = false;
        self.tight = false;
    }

    /// The peer won't confirm what was sent so far.
    pub(crate) fn forget(&mut self) {
        self.timed = None;
    }

    fn pause(&self, now: Instant) -> Duration {
        match self.overdue(Self::SLACK, now) {
            true => Session::CALL_FILE_INTERVAL,
            false => Session::CALL_FILE_INTERVAL - self.saved,
        }
    }

    /// Don't wait for a late confirmation to learn that it is late.
    fn overdue(&self, delay: Duration, now: Instant) -> bool {
        self.timed
            .zip(self.quickest)
            .is_some_and(|((_, at), q)| now.saturating_duration_since(at) > q + delay)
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
    fn a_queue_holds_back_the_next_chunk() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut pace = Pace::default();
        let mut now = start;
        let mut after = |pace: &mut Pace, took| {
            pace.sent(1, now);
            now += ms(took);
            pace.confirmed(now);
            pace.hold
        };
        assert!(pace.has_room(0, None, start));
        assert!(!pace.has_room(1, Some(start), start + ms(5000)), "unknown");
        for hold in [200, 100, 50, 0] {
            assert_eq!(after(&mut pace, 50), ms(hold));
        }
        assert_eq!(after(&mut pace, 150), ms(0), "within the usual variation");
        assert_eq!(after(&mut pace, 151), ms(80));
        assert_eq!(after(&mut pace, 50), ms(72));
        assert_eq!(after(&mut pace, 151), ms(144));
        assert_eq!(after(&mut pace, 250), ms(600), "the queue has to drain");
        let sent = start + ms(9000);
        assert!(!pace.has_room(1, Some(sent), sent + ms(5000)));
        assert!(!pace.has_room(0, Some(sent), sent + ms(599)));
        assert!(pace.has_room(0, Some(sent), sent + ms(600)));
        // It recovers step by step.
        let calm = (0..40).position(|_| after(&mut pace, 60).is_zero());
        assert_eq!(calm, Some(25));

        // A route that stays slow after the longest pause is just slower.
        while after(&mut pace, 700) < Pace::LONGEST_HOLD {}
        assert_eq!(after(&mut pace, 700), Pace::LONGEST_HOLD * 9 / 10);
        assert_eq!(pace.quickest, Some(ms(700)));
        pace.release();
        assert!(pace.has_room(1, Some(now), now));

        // A missing confirmation stops the next chunk before it arrives.
        pace.sent(1, now);
        assert!(pace.has_room(1, Some(now), now + ms(800)));
        assert!(!pace.has_room(1, Some(now), now + ms(801)));
        assert!(pace.has_room(0, Some(now), now + ms(801)));
    }

    /// One direction through a relay that refills the allowance of a client
    /// every 100 ms and reads nothing while it is used up.
    struct Limited {
        rate: i64,
        left: i64,
        refilled: i64,
        free: i64,
    }

    impl Limited {
        const TRAVEL: i64 = 20;

        fn new(rate: i64) -> Self {
            let left = rate / 10;
            Self {
                rate,
                left,
                refilled: 0,
                free: 0,
            }
        }

        /// Arrival time in milliseconds of what is sent `now`.
        fn send(&mut self, now: i64, mut bytes: i64) -> i64 {
            let (each, mut at) = (self.rate / 10, now.max(self.free));
            while bytes > 0 {
                let periods = (at - self.refilled) / 100;
                self.left = (self.left + periods * each).min(each);
                self.refilled += periods * 100;
                self.left -= bytes.min(1300);
                bytes -= 1300;
                if self.left <= 0 {
                    at = self.refilled + (1 - self.left / each) * 100;
                }
            }
            self.free = at;
            at + Self::TRAVEL
        }
    }

    /// Share of voice in percent that is too late to be played while 50 chunks
    /// are sent, and the time for them in milliseconds.
    fn call_with_a_file(rate: i64) -> (usize, i64) {
        let start = Instant::now();
        let at = |ms: i64| start + Duration::from_millis(ms as u64);
        let (mut up, mut down) = (Limited::new(rate), Limited::new(rate));
        let (mut pace, mut sent_at) = (Pace::default(), None);
        let (mut sent, mut confirmed, mut delays) = (0, 0, Vec::new());
        let mut confirmations = std::collections::VecDeque::new();
        for now in 0.. {
            if now % 20 == 0 {
                delays.push(up.send(now, 870) - now);
                down.send(now, 870);
            }
            while confirmations.front().is_some_and(|due| *due <= now) {
                confirmations.pop_front();
                confirmed += 1;
                pace.confirmed(at(now));
            }
            if confirmed == 50 {
                let quickest = delays.iter().min().unwrap();
                let late = delays.iter().filter(|d| *d - quickest > 250).count();
                return (100 * late / delays.len(), now);
            }
            let open = sent - confirmed;
            let line = Bulk::sender(true, sent_at, &pace);
            // The worker takes its turns every few milliseconds.
            if now % 5 == 0
                && sent < 50
                && line.admits(open, sent_at, at(now))
                && pace.has_room(open, sent_at, at(now))
            {
                sent += 1;
                sent_at = Some(at(now));
                pace.sent(open + 1, at(now));
                let written = up.send(now, 4600) + 10;
                confirmations.push_back(down.send(written, 170) + 5);
            }
        }
        unreachable!()
    }

    #[test]
    fn a_file_leaves_room_for_voice_on_a_limited_relay() {
        // Voice needs 43.5 kB per second.
        for rate in [52_000, 56_000, 60_000, 68_000, 80_000] {
            let (late, took) = call_with_a_file(rate);
            assert!(late <= 6, "{late}% of the voice was late at {rate}");
            let spare = 50 * 4600 * 1000 / (rate - 43_500);
            assert!(took < 4 * spare, "{took} ms at {rate}");
        }
        // A quick route isn't slowed down.
        assert!(call_with_a_file(2_000_000).1 < 3000);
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
