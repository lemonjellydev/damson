//! Buffers incoming audio for playback in 20 ms blocks. After an underrun,
//! rebuild the startup buffer. If the queue stays above that target, crossfade
//! two blocks into one to reduce latency without an abrupt sample boundary.
use damson_core::voice::{SAMPLES, Samples};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const BLOCK: Duration = Duration::from_millis(20);

/// Target buffer depth at startup and after an underrun.
const START: usize = 2;
/// At capacity, evict the oldest block to bound playback latency.
const LIMIT: usize = 10;
pub(super) const MAX_AGE: Duration = Duration::from_millis(BLOCK.as_millis() as u64 * LIMIT as u64);
/// Observation period for one surplus block. A larger sustained surplus
/// shortens the interval before the next crossfade.
const CALM: Duration = Duration::from_secs(20);

pub(super) struct Playback {
    queue: VecDeque<(Instant, Samples)>,
    playing: bool,
    /// Minimum queue depth immediately after a read since `checked`.
    low: usize,
    checked: Instant,
}

impl Playback {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            queue: VecDeque::with_capacity(LIMIT),
            playing: false,
            low: usize::MAX,
            checked: now,
        }
    }

    pub(super) fn push(&mut self, now: Instant, data: Samples) {
        if self.queue.len() == LIMIT {
            self.queue.pop_front();
        }
        self.queue.push_back((now, data));
    }

    #[cfg(test)]
    pub(super) fn pull(&mut self, now: Instant) -> Option<Samples> {
        self.pull_timed(now).map(|p| p.1)
    }
    pub(super) fn pull_timed(&mut self, now: Instant) -> Option<(Instant, Samples)> {
        // A stalled output device may resume after the playback deadline.
        // Discard stale samples and rebuild the buffer before resuming.
        while self
            .queue
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= MAX_AGE)
        {
            self.queue.pop_front();
            self.playing = false;
        }
        if !self.playing {
            let (since, _) = self.queue.front()?;
            // Bound the wait for a partial buffer when the peer stops sending, for example on mute.
            if self.queue.len() < START && now.duration_since(*since) < BLOCK * START as u32 {
                return None;
            }
            self.playing = true;
            self.restart(now);
        }
        let Some((at, mut data)) = self.queue.pop_front() else {
            self.playing = false;
            return None;
        };
        self.low = self.low.min(self.queue.len());
        // Only collapse blocks that remained surplus throughout the observation period.
        let spare = (self.low + 1).saturating_sub(START);
        if spare > 0
            && now.duration_since(self.checked) >= CALM / spare as u32
            && let Some((_, next)) = self.queue.pop_front()
        {
            fade(&mut data, &next);
            self.restart(now);
        }
        // Expire the low-water mark so a past underrun cannot prevent future catch-up.
        if now.duration_since(self.checked) >= CALM {
            self.restart(now);
        }
        Some((at, data))
    }

    pub(super) fn clear(&mut self) {
        self.queue.clear();
        self.playing = false;
    }

    fn restart(&mut self, now: Instant) {
        self.low = usize::MAX;
        self.checked = now;
    }
}

/// Blend from the first sample of `data` to the last sample of `next` in place.
fn fade(data: &mut Samples, next: &Samples) {
    const LAST: i32 = SAMPLES as i32 - 1;
    for (i, (a, b)) in (0..).zip(data.iter_mut().zip(next.iter())) {
        *a = ((i32::from(*a) * (LAST - i) + i32::from(*b) * i) / LAST) as i16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(n: i16) -> Samples {
        Box::new([n; SAMPLES])
    }
    /// Simulate steady playback with one arrival per 20 ms read.
    fn steady(p: &mut Playback, zero: Instant, first: u32, count: u32) -> Vec<Option<Samples>> {
        (first..first + count)
            .map(|n| {
                p.push(zero + BLOCK * n, data(n as i16));
                p.pull(zero + BLOCK * n)
            })
            .collect()
    }

    #[test]
    fn it_waits_for_a_second_block_and_then_plays_without_a_break() {
        let zero = Instant::now();
        let mut p = Playback::new(zero);
        let heard = steady(&mut p, zero, 0, 3000);
        assert!(heard[0].is_none());
        for (n, data) in heard[1..].iter().enumerate() {
            assert_eq!(data.as_ref().unwrap()[0], n as i16);
        }
    }
    #[test]
    fn a_single_last_block_is_played_too() {
        let zero = Instant::now();
        let mut p = Playback::new(zero);
        p.push(zero, data(1));
        assert!(p.pull(zero + BLOCK).is_none());
        assert!(p.pull(zero + 2 * BLOCK).is_some());
    }
    #[test]
    fn a_burst_is_bounded_and_keeps_the_newest() {
        let zero = Instant::now();
        let mut p = Playback::new(zero);
        (0..50).for_each(|n| p.push(zero, data(n)));
        let heard: Vec<_> = std::iter::from_fn(|| p.pull(zero)).map(|d| d[0]).collect();
        assert_eq!(heard, (50 - LIMIT as i16..50).collect::<Vec<_>>());
    }
    #[test]
    fn it_catches_up_without_a_jump() {
        let zero = Instant::now();
        let mut p = Playback::new(zero);
        (0..LIMIT as i16 - 1).for_each(|n| p.push(zero, data(n)));
        let first = LIMIT as u32 - 1;
        // Keep all of the initial blocks within the playback deadline.
        let heard = steady(&mut p, zero - BLOCK * first, first, 5000);
        assert_eq!(p.queue.len(), START - 1);
        let faded = |d: &&Samples| d[0] != d[SAMPLES - 1];
        assert_eq!(heard.iter().flatten().filter(faded).count(), LIMIT - START);
        // Consecutive sample values reveal any discontinuity between blocks.
        let mut next = 0;
        for d in heard.iter().flatten() {
            assert_eq!(d[0], next);
            next = d[SAMPLES - 1] + 1;
        }
    }
    #[test]
    fn old_audio_expires_even_when_fresh_samples_follow_a_stall() {
        let zero = Instant::now();
        let mut p = Playback::new(zero);
        p.push(zero, data(1));
        p.push(zero, data(2));
        let next = zero + Duration::from_secs(2);
        p.push(next, data(3));
        p.push(next, data(4));
        assert_eq!(p.pull(next).unwrap()[0], 3);
        assert!(p.pull(next + Duration::from_millis(220)).is_none());
    }
    #[test]
    fn playback_rebuffers_after_the_speaker_stalls() {
        let start = Instant::now();
        let mut p = Playback::new(start);
        p.push(start, data(1));
        p.push(start, data(2));
        assert_eq!(p.pull(start).unwrap()[0], 1);
        let later = start + BLOCK * LIMIT as u32;
        p.push(later, data(3));
        assert!(p.pull(later).is_none());
        p.push(later + BLOCK, data(4));
        assert_eq!(p.pull(later + BLOCK).unwrap()[0], 3);
    }
    #[test]
    fn nothing_from_before_is_left_after_clearing() {
        let zero = Instant::now();
        let mut p = Playback::new(zero);
        steady(&mut p, zero, 0, 5);
        p.clear();
        assert!(p.pull(zero + BLOCK * 6).is_none());
        // An underrun restores the startup threshold.
        steady(&mut p, zero, 6, 3);
        p.clear();
        p.push(zero + BLOCK * 9, data(9));
        assert!(p.pull(zero + BLOCK * 9).is_none());
    }
}
