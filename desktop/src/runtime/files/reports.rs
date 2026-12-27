//! Delay progress reports while a call with another friend shares the link.
//! Each report frees one chunk in the sender's window. Holding reports for
//! chunks already written leaves less file data in transit ahead of voice.
//! A sender with a call of its own can stop before filling the window, so
//! the receiver must also release reports without further writes.
use damson_core::file::{CHUNK_BYTES, WINDOW_BYTES};
use damson_transport::Session;
use std::time::{Duration, Instant};

const PIECE: u64 = CHUNK_BYTES as u64;
const WINDOW: u64 = WINDOW_BYTES / PIECE;
const TRANSIT: u64 = Session::CALL_FILE_CHUNKS;
const SPACING: Duration = Session::CALL_FILE_INTERVAL;
// Release a pending report after a quiet interval, even with a partial window.
const QUIET: Duration = Duration::from_millis(250);
// Periodically check for a sender that has resumed full speed.
const RECHECK: Duration = Duration::from_secs(2);

pub(super) struct Reports {
    size: u64,
    written: u64,
    reported: u64,
    /// Estimated sender window in chunks, including unreported writes.
    window: u64,
    checked: Instant,
    last_report: Option<Instant>,
    /// Last completed write or progress report.
    active: Instant,
}

impl Reports {
    pub(super) fn new(size: u64, now: Instant) -> Self {
        Self {
            size,
            written: 0,
            reported: 0,
            window: WINDOW,
            checked: now,
            last_report: None,
            active: now,
        }
    }

    /// Writes arrive in order. Only the final chunk can be short.
    pub(super) fn written(&mut self, written: u64, now: Instant) {
        self.written = written;
        self.active = now;
    }

    /// Report one completed chunk per packet, including when draining a backlog.
    pub(super) fn next(&mut self, limited: bool, now: Instant) -> Option<u64> {
        if self.reported == self.written {
            return None;
        }
        // The sender requires the final progress report before sending End.
        if limited && self.written < self.size && !self.due(now) {
            return None;
        }
        self.reported = (self.reported + PIECE).min(self.written);
        self.last_report = Some(now);
        self.active = now;
        Some(self.reported)
    }

    fn due(&mut self, now: Instant) -> bool {
        let held = (self.written - self.reported) / PIECE;
        if held > self.window || now.duration_since(self.checked) >= RECHECK {
            self.window = WINDOW;
            self.checked = now;
        }
        if held + TRANSIT <= self.window && now.duration_since(self.active) >= QUIET {
            self.window = held;
            self.checked = now;
        }
        held + TRANSIT > self.window
            && self
                .last_report
                .is_none_or(|t| now.duration_since(t) >= SPACING)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A serial link with fixed propagation delay in each direction.
    struct Line {
        pieces: u64,
        /// Milliseconds per piece and per direction of travel.
        piece: u64,
        travel: u64,
    }
    struct Run {
        /// Pieces in transit after each millisecond.
        transit: Vec<u64>,
        arrivals: Vec<u64>,
        last_report: u64,
    }
    fn full(_: u64) -> u64 {
        0
    }

    /// `senders` is the number of files and pictures that share the uplink
    /// during a call at the sending endpoint. Zero models no such call.
    fn run(line: &Line, size: u64, senders: impl Fn(u64) -> u64) -> Run {
        let zero = Instant::now();
        let at = |ms| zero + Duration::from_millis(ms);
        let mut reports = Reports::new(size, zero);
        let (mut sent, mut known, mut last_sent, mut free) = (0, 0, None, 0);
        let (mut coming, mut returning) = (VecDeque::new(), VecDeque::new());
        let (mut written, mut reported) = (0, 0);
        let mut result = Run {
            transit: Vec::new(),
            arrivals: Vec::new(),
            last_report: 0,
        };
        for ms in 0.. {
            assert!(ms < 600_000, "stopped at {reported} of {size}");
            while returning.front().is_some_and(|(t, _)| *t <= ms) {
                known = returning.pop_front().unwrap().1;
            }
            if known == size {
                return result;
            }
            loop {
                let (window, wait) = match senders(ms) {
                    0 => (WINDOW, 0),
                    n => ((TRANSIT / n).max(1), 40 * n),
                };
                if sent == size
                    || sent - known + (size - sent).min(PIECE) > window * PIECE
                    || last_sent.is_some_and(|t| ms < t + wait)
                {
                    break;
                }
                sent += (size - sent).min(PIECE);
                last_sent = Some(ms);
                free = free.max(ms) + line.piece;
                coming.push_back((free + line.travel, sent));
            }
            while coming.front().is_some_and(|(t, _)| *t <= ms) {
                written = coming.pop_front().unwrap().1;
                reports.written(written, at(ms));
                result.arrivals.push(ms);
            }
            while let Some(n) = reports.next(true, at(ms)) {
                assert_eq!(n, (reported + PIECE).min(size), "one piece per report");
                assert!(n <= written);
                reported = n;
                result.last_report = ms;
                returning.push_back((ms + line.travel, n));
            }
            result.transit.push((sent - written).div_ceil(PIECE));
        }
        unreachable!()
    }

    #[test]
    fn a_full_window_moves_out_of_the_line() {
        for (piece, travel) in [(1, 25), (20, 25), (62, 25)] {
            let line = Line {
                pieces: 200,
                piece,
                travel,
            };
            let r = run(&line, line.pieces * PIECE, full);
            // The first window is on its way before the first report.
            let settled = (WINDOW * piece.max(40) + 200) as usize;
            let end = *r.arrivals.last().unwrap() as usize;
            let most = r.transit[settled..end].iter().max().unwrap();
            assert!(*most <= TRANSIT, "{most} pieces in transit");
        }
    }

    #[test]
    fn two_limited_sides_keep_most_of_the_speed() {
        for (travel, senders) in [(0, 1), (25, 1), (0, 2), (25, 2), (0, 4), (25, 4)] {
            let line = Line {
                pieces: 200,
                piece: 5,
                travel,
            };
            let r = run(&line, line.pieces * PIECE, |_| senders);
            let longest = r.arrivals.windows(2).map(|w| w[1] - w[0]).max().unwrap();
            assert!(longest <= 400, "no piece for {longest} ms");
            let time = *r.arrivals.last().unwrap();
            assert!(time < 200 * 40 * senders * 3 / 2, "took {time} ms");
        }
    }

    #[test]
    fn a_sender_that_stops_limiting_itself_is_noticed() {
        for (piece, wait) in [(5, 1500), (62, 4500)] {
            let line = Line {
                pieces: 300,
                piece,
                travel: 25,
            };
            let r = run(&line, line.pieces * PIECE, |ms| (ms < 5000).into());
            let end = *r.arrivals.last().unwrap() as usize;
            let most = r.transit[5000 + wait..end].iter().max().unwrap();
            assert!(*most <= TRANSIT, "{most} pieces in transit");
        }
    }

    #[test]
    fn a_long_way_or_a_slow_line_still_moves() {
        for (piece, travel) in [(5, 400), (300, 25)] {
            let line = Line {
                pieces: 40,
                piece,
                travel,
            };
            let r = run(&line, line.pieces * PIECE, full);
            let longest = r.arrivals.windows(2).map(|w| w[1] - w[0]).max().unwrap();
            assert!(
                longest <= 2 * travel + piece + 300,
                "no piece for {longest} ms"
            );
        }
    }

    #[test]
    fn the_end_is_reported_at_once() {
        for size in [
            1,
            PIECE,
            PIECE + 1,
            14 * PIECE,
            WINDOW * PIECE,
            33 * PIECE + 7,
        ] {
            let line = Line {
                pieces: size.div_ceil(PIECE),
                piece: 5,
                travel: 25,
            };
            for senders in 0..3 {
                let r = run(&line, size, |_| senders);
                assert_eq!(r.arrivals.len() as u64, line.pieces);
                assert_eq!(r.last_report, *r.arrivals.last().unwrap());
            }
        }
    }

    #[test]
    fn everything_is_reported_when_the_call_ends() {
        let now = Instant::now();
        let mut reports = Reports::new(20 * PIECE, now);
        reports.written(14 * PIECE, now);
        assert_eq!(reports.next(true, now), None);
        for n in 1..=14 {
            assert_eq!(reports.next(false, now), Some(n * PIECE));
        }
        assert_eq!(reports.next(false, now), None);
    }
}
