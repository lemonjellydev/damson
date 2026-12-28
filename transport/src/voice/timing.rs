//! Speech, shared audio and call pulses share one ordered stream. A pause
//! confirmation follows every sample already queued by the sender.
//!
//! Each endpoint measures elapsed time from sending `Answer` or `Start`.
//! The clocks have different origins, so changes in their offset measure
//! added delay. Peer timestamps affect audio pacing only.
use super::{Packet, REFRESH, invalid};
use std::io;
use std::time::{Duration, Instant};

const MAX_EXTRA_MS: i128 = 250;
/// Maximum round trip for calibrating delay. A pulse can itself be
/// queued behind a stalled connection.
const ROUND_MS: u64 = 1500;
/// Minimum interval between immediate replies to pause transitions.
const ANSWER_INTERVAL: Duration = Duration::from_millis(50);

pub(super) struct Timing {
    started: Instant,
    /// Highest elapsed time sent and highest echoed by the peer.
    sent_ms: u64,
    confirmed_ms: u64,
    progress: Instant,
    answered: Option<Instant>,
    last_ms: u64,
    /// Minimum observed clock offset. Discard audio until calibrated.
    baseline_ms: Option<i128>,
    /// A calibration pulse must echo a timestamp at or beyond this point
    /// in the local stream. Zero denotes the start of the call.
    empty_ms: Option<u64>,
    late_since: Option<Instant>,
    request_pause: bool,
    paused: bool,
}

impl Timing {
    pub(super) fn new(started: Instant) -> Self {
        Self {
            started,
            sent_ms: 0,
            confirmed_ms: 0,
            progress: started,
            answered: None,
            last_ms: 0,
            baseline_ms: None,
            empty_ms: Some(0),
            late_since: None,
            request_pause: false,
            paused: false,
        }
    }

    /// Exclude call setup from the timeout for outgoing progress.
    pub(super) fn connected(&mut self, now: Instant) {
        self.progress = now;
    }

    fn elapsed_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.started)
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    }

    pub(super) fn stamp(&mut self, now: Instant) -> u64 {
        self.sent_ms = self.elapsed_ms(now);
        self.sent_ms
    }

    /// Allow the first round trip and both pulse timers before applying
    /// the shorter limit for interruptions on an established path.
    pub(super) fn grace(&self) -> Duration {
        if self.confirmed_ms == 0 {
            REFRESH * 6
        } else {
            REFRESH * 2
        }
    }

    /// Incoming pulses alone cannot reveal an outage in the outgoing direction.
    pub(super) fn paused(&self, now: Instant) -> bool {
        self.paused || now.saturating_duration_since(self.progress) >= self.grace() + REFRESH
    }

    pub(super) fn pulse(&mut self, now: Instant) -> Packet {
        if self
            .late_since
            .is_some_and(|since| now.saturating_duration_since(since) >= REFRESH)
        {
            self.request_pause = true;
        }
        Packet::TimedPulse {
            elapsed_ms: self.stamp(now),
            heard_ms: self.last_ms,
            pause: self.request_pause,
            paused: self.paused,
        }
    }

    /// Returns whether to send an immediate reply. The echo in `heard_ms`
    /// confirms neither playback nor durable message delivery.
    pub(super) fn feedback(
        &mut self,
        sent_ms: u64,
        heard_ms: u64,
        pause: bool,
        paused: bool,
        now: Instant,
    ) -> io::Result<bool> {
        if heard_ms < self.confirmed_ms || heard_ms > self.sent_ms {
            return Err(invalid());
        }
        if heard_ms > self.confirmed_ms {
            self.confirmed_ms = heard_ms;
            self.progress = now;
        }
        // The first pulse after a change follows all audio sent before it.
        let mut answer = self.paused != pause;
        self.paused = pause;
        let transit = self.arrived(sent_ms, now)?;
        if paused && self.request_pause {
            self.request_pause = false;
            self.late_since = None;
            self.baseline_ms = None;
            self.empty_ms = Some(self.elapsed_ms(now));
            answer = true;
        } else if self.empty_ms.is_some_and(|empty| heard_ms >= empty) {
            self.empty_ms = None;
            if self.elapsed_ms(now).saturating_sub(heard_ms) <= ROUND_MS {
                self.baseline_ms = Some(transit);
            } else {
                self.request_pause = true;
                answer = true;
            }
        }
        let recent = |at| now.saturating_duration_since(at) < ANSWER_INTERVAL;
        if !answer || self.answered.is_some_and(recent) {
            return Ok(false);
        }
        self.answered = Some(now);
        Ok(true)
    }

    pub(super) fn late(&mut self, sent_ms: u64, now: Instant) -> io::Result<bool> {
        self.arrived(sent_ms, now)?;
        Ok(self.baseline_ms.is_none() || self.late_since.is_some() || self.request_pause)
    }

    /// Offset between the local arrival clock and the remote send clock.
    fn arrived(&mut self, sent_ms: u64, now: Instant) -> io::Result<i128> {
        if sent_ms < self.last_ms {
            return Err(invalid());
        }
        // Allow 1 ms each second for clocks that drift apart.
        let drift = i128::from(sent_ms / 1000 - self.last_ms / 1000);
        self.last_ms = sent_ms;
        let transit = i128::from(self.elapsed_ms(now)) - i128::from(sent_ms);
        self.baseline_ms = self.baseline_ms.map(|b| transit.min(b + drift));
        if self.baseline_ms.is_some_and(|b| transit - b > MAX_EXTRA_MS) {
            self.late_since.get_or_insert(now);
        } else {
            self.late_since = None;
        }
        Ok(transit)
    }
}

#[cfg(test)]
mod tests;
