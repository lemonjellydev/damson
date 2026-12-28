//! A clip advances only through decoded media. Device underrun silence does
//! not count as played audio. A seek starts a new clock at the first returned
//! presentation time, which can precede the requested position.
use crate::picture::playing::{MAX_LENGTH_US, STEP_US, Sound};
use std::io;
use std::time::Instant;

enum Source {
    Silent { base_us: u32, anchor: Instant },
    Device { rate: u32, origin: u64, played: u64 },
}

pub struct Clock {
    source: Source,
    position_us: u32,
    ready_us: u32,
    paused: bool,
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

// Round absolute timestamps before subtracting. A sequence of 29.97 fps
// frames then covers exactly the same samples as one continuous interval.
fn frames(us: u32, rate: u32) -> u64 {
    Sound { rate, channels: 1 }.position(i64::from(us)) as u64
}

impl Clock {
    /// Pass None for a silent track or when no output device is available.
    pub fn new(start_us: u32, output_rate: Option<u32>, now: Instant) -> io::Result<Self> {
        if start_us >= MAX_LENGTH_US {
            return Err(invalid());
        }
        let source = match output_rate {
            None => Source::Silent {
                base_us: start_us,
                anchor: now,
            },
            Some(rate @ (22_050 | 24_000 | 32_000 | 44_100 | 48_000)) => Source::Device {
                rate,
                origin: frames(start_us, rate),
                played: 0,
            },
            _ => return Err(invalid()),
        };
        Ok(Self {
            source,
            position_us: start_us,
            ready_us: start_us,
            paused: false,
        })
    }

    /// The caller validates each step against the format and the active seek.
    /// Set the clock back in motion only when more media has actually arrived.
    pub fn extend(&mut self, at_us: u32, until_us: u32, now: Instant) -> io::Result<()> {
        if at_us != self.ready_us
            || until_us <= at_us
            || until_us > MAX_LENGTH_US
            || until_us - at_us > STEP_US
        {
            return Err(invalid());
        }
        self.advance_silent(now);
        if self.position_us == self.ready_us {
            self.rebase(now);
        }
        self.ready_us = until_us;
        Ok(())
    }

    fn rebase(&mut self, now: Instant) {
        if let Source::Silent { base_us, anchor } = &mut self.source {
            *base_us = self.position_us;
            *anchor = now;
        }
    }

    fn advance_silent(&mut self, now: Instant) {
        if !self.paused
            && let Source::Silent { base_us, anchor } = self.source
        {
            let elapsed = now.saturating_duration_since(anchor).as_micros();
            let available = self.ready_us - base_us;
            self.position_us = self
                .position_us
                .max(base_us + elapsed.min(u128::from(available)) as u32);
        }
    }

    /// Audio frames since the current seek, excluding device-inserted silence.
    /// A frame includes all channels. Muted media still consumes frames.
    pub fn advance(&mut self, now: Instant, consumed: u64) -> io::Result<u32> {
        match &mut self.source {
            Source::Silent { .. } if consumed == 0 => self.advance_silent(now),
            Source::Silent { .. } => return Err(invalid()),
            Source::Device {
                rate,
                origin,
                played,
            } => {
                let ready = frames(self.ready_us, *rate) - *origin;
                if consumed < *played || consumed > ready || (self.paused && consumed != *played) {
                    return Err(invalid());
                }
                if !self.paused && (consumed > *played || consumed == ready) {
                    *played = consumed;
                    self.position_us = if consumed == ready {
                        self.ready_us
                    } else {
                        let time = (*origin + consumed) * 1_000_000 / u64::from(*rate);
                        self.position_us.max(time as u32)
                    };
                }
            }
        }
        Ok(self.position_us)
    }

    /// Preserve the playhead, pause state and buffered limit on device loss.
    pub fn without_device(&mut self, now: Instant) {
        self.source = Source::Silent {
            base_us: self.position_us,
            anchor: now,
        };
    }

    /// Stop the device and account for its final callback before pausing.
    pub fn pause(&mut self, paused: bool, now: Instant) {
        if paused != self.paused {
            self.advance_silent(now);
            self.rebase(now);
            self.paused = paused;
        }
    }

    pub fn buffered_us(&self) -> u32 {
        self.ready_us - self.position_us
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn stalls_and_pause_exclude_time_without_media() {
        let start = Instant::now();
        let at = |n| start + Duration::from_millis(n);
        let mut clock = Clock::new(0, None, start).unwrap();
        clock.extend(0, 40_000, at(500)).unwrap();
        assert_eq!(clock.advance(at(510), 0).unwrap(), 10_000);
        assert_eq!(clock.advance(at(700), 0).unwrap(), 40_000);
        clock.extend(40_000, 120_000, at(900)).unwrap();
        assert_eq!(clock.advance(at(910), 0).unwrap(), 50_000);
        clock.pause(true, at(920));
        assert_eq!(clock.advance(at(990), 0).unwrap(), 60_000);
        clock.pause(false, at(1100));
        assert_eq!(clock.advance(at(1105), 0).unwrap(), 65_000);
        assert_eq!(clock.advance(at(1104), 0).unwrap(), 65_000);
        assert_eq!(clock.buffered_us(), 55_000);
        assert!(clock.advance(at(1106), 1).is_err());
    }

    #[test]
    fn device_consumption_is_the_only_audio_clock() {
        let t = Instant::now();
        let later = t + Duration::from_secs(8);
        let mut clock = Clock::new(0, Some(48_000), t).unwrap();
        clock.extend(0, 100_000, t).unwrap();
        assert_eq!(clock.advance(t, 480).unwrap(), 10_000);
        assert_eq!(clock.advance(later, 480).unwrap(), 10_000);
        assert!(clock.advance(later, 479).is_err());
        assert!(clock.advance(later, 4801).is_err());
        clock.pause(true, later);
        assert!(clock.advance(later, 481).is_err());
        assert_eq!(clock.advance(later, 480).unwrap(), 10_000);
        clock.pause(false, later);
        assert_eq!(clock.advance(later, 4800).unwrap(), 100_000);
        assert_eq!(clock.buffered_us(), 0);
    }

    #[test]
    fn a_seek_between_audio_frames_waits_for_the_device() {
        let t = Instant::now();
        let mut clock = Clock::new(11, Some(48_000), t).unwrap();
        clock.extend(11, 100_011, t).unwrap();
        assert_eq!(clock.advance(t, 0).unwrap(), 11);
        assert_eq!(clock.advance(t, 1).unwrap(), 41);
        assert_eq!(clock.advance(t, 4800).unwrap(), 100_011);
        clock.extend(100_011, 150_011, t).unwrap();
        assert_eq!(clock.advance(t, 4800).unwrap(), 100_011);
    }

    #[test]
    fn fractional_frame_rate_does_not_accumulate_audio_drift() {
        let t = Instant::now();
        for rate in [22_050, 24_000, 32_000, 44_100, 48_000] {
            let mut clock = Clock::new(0, Some(rate), t).unwrap();
            let mut previous = 0;
            for frame in 1u64..=17_982 {
                let until = (frame * 1_001_000 / 30) as u32;
                let output = (f64::from(until) * f64::from(rate) / 1e6).round() as u64;
                clock.extend(previous, until, t).unwrap();
                assert_eq!(clock.advance(t, output).unwrap(), until);
                previous = until;
            }
        }
    }

    #[test]
    fn discontinuities_require_a_fresh_clock() {
        let t = Instant::now();
        for rate in [0, 8_000, 22_051, 96_000] {
            assert!(Clock::new(0, Some(rate), t).is_err());
        }
        assert!(Clock::new(600_000_000, None, t).is_err());
        let mut clock = Clock::new(50_000, None, t).unwrap();
        for (start, end) in [
            (0, 60_000),
            (51_000, 60_000),
            (50_000, 50_000),
            (50_000, 250_001),
        ] {
            assert!(clock.extend(start, end, t).is_err());
        }
        assert_eq!(clock.buffered_us(), 0);
    }
}
