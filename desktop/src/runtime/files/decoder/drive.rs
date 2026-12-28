//! Synchronize presentation with decoded audio. The decoder owns the
//! bounded queue. Presenting a picture releases its credit independently
//! of the interface acknowledging the previous frame.
use super::{clip::Playback, clock::Clock};
use crate::picture::{
    Frame, Picture,
    playing::{Format, Sound, Step},
};
use std::{io, time::Instant};

pub(super) trait Speaker {
    fn append(&mut self, pcm: &[i16]) -> io::Result<()>;
    fn consumed(&self) -> io::Result<u64>;
    fn pause(&mut self, paused: bool) -> io::Result<()>;
}

struct Track {
    speaker: Option<Box<dyn Speaker>>,
    clock: Clock,
    until: u32,
}

impl Track {
    // Loss of the output device does not invalidate decoded video. Keep the
    // clip silent until an explicit seek or replay selects a new device.
    fn advance(&mut self, now: Instant) -> io::Result<u32> {
        let frames = match self.speaker.as_ref().map(|s| s.consumed()) {
            Some(Ok(frames)) => frames,
            Some(Err(_)) => {
                self.speaker = None;
                self.clock.without_device(now);
                0
            }
            None => 0,
        };
        self.clock.advance(now, frames)
    }

    fn pause(&mut self, paused: bool, now: Instant) -> io::Result<()> {
        if paused {
            if let Some(s) = &mut self.speaker {
                s.pause(true)?;
            }
            self.advance(now)?;
        }
        self.clock.pause(paused, now);
        if !paused && let Some(s) = &mut self.speaker {
            s.pause(false)?;
        }
        Ok(())
    }

    fn queue(&mut self, step: &Step, now: Instant) -> io::Result<()> {
        if step.until_us == self.until {
            return Ok(());
        }
        self.clock.extend(step.at_us, step.until_us, now)?;
        if let Some(s) = &mut self.speaker {
            s.append(&step.sound)?;
        }
        self.until = step.until_us;
        Ok(())
    }
}

pub(super) struct Display {
    pub frame: u64,
    pub at_ms: u32,
    pub picture: Picture,
}

pub(super) struct Player {
    format: Format,
    track: Option<Track>,
    position_us: u32,
    paused: bool,
    pending: Option<(u32, Vec<u8>)>,
    next: u64,
    showing: Option<u64>,
}

impl Player {
    pub fn new(format: Format) -> Self {
        Self {
            format,
            track: None,
            position_us: 0,
            paused: false,
            pending: None,
            next: 0,
            showing: None,
        }
    }

    pub fn pause(&mut self, paused: bool, now: Instant) -> io::Result<()> {
        if self.paused != paused
            && let Some(track) = &mut self.track
        {
            track.pause(paused, now)?;
        }
        self.paused = paused;
        Ok(())
    }

    pub fn seek(&mut self, channel: &mut dyn Playback, to_ms: u32) {
        self.track = None;
        self.pending = None;
        self.position_us = to_ms.saturating_mul(1000).min(self.format.length_us);
        channel.seek(self.position_us);
    }

    /// The sink opens paused. A missing output device selects a silent clock.
    /// Attach only after the first validated step of the new seek arrives.
    fn attach(
        &mut self,
        step: &Step,
        now: Instant,
        open: impl FnOnce(Sound) -> Option<Box<dyn Speaker>>,
    ) -> io::Result<()> {
        let speaker = self.format.sound.and_then(open);
        let rate = self
            .format
            .sound
            .filter(|_| speaker.is_some())
            .map(|s| s.rate);
        let mut clock = Clock::new(step.at_us, rate, now)?;
        clock.pause(true, now);
        let mut track = Track {
            clock,
            speaker,
            until: step.at_us,
        };
        track.queue(step, now)?;
        if !self.paused {
            track.pause(false, now)?;
        }
        self.track = Some(track);
        Ok(())
    }

    /// Call after every response, even when the interface is covered.
    /// The newest due frame replaces a late one without holding its pixels.
    pub fn advance(
        &mut self,
        channel: &mut dyn Playback,
        now: Instant,
        open: impl FnOnce(Sound) -> Option<Box<dyn Speaker>>,
    ) -> io::Result<()> {
        if let Some(step) = channel.latest() {
            if let Some(track) = &mut self.track {
                track.queue(step, now)?;
            } else {
                self.attach(step, now, open)?;
            }
        }
        let Some(track) = &mut self.track else {
            return Ok(());
        };
        self.position_us = track.advance(now)?;
        while channel.peek().is_some_and(|s| s.at_us <= self.position_us) {
            let step = channel.take().ok_or(io::ErrorKind::InvalidData)?;
            if let Some(pixels) = step.frame {
                self.pending = Some((step.at_us / 1000, pixels));
            }
        }
        Ok(())
    }

    pub fn shown(&mut self, frame: u64) {
        if self.showing == Some(frame) {
            self.showing = None;
        }
    }

    pub fn display(&mut self) -> Option<Display> {
        if self.showing.is_some() {
            return None;
        }
        let (at_ms, rgba) = self.pending.take()?;
        self.next = self.next.checked_add(1)?;
        self.showing = Some(self.next);
        let picture = Picture {
            width: self.format.width,
            height: self.format.height,
            frames: vec![Frame { delay_ms: 0, rgba }],
        };
        Some(Display {
            frame: self.next,
            at_ms,
            picture,
        })
    }

    pub fn at_ms(&self) -> u32 {
        self.position_us / 1000
    }

    pub fn waiting(&self) -> bool {
        self.track
            .as_ref()
            .is_none_or(|t| t.clock.buffered_us() == 0)
    }

    pub fn ended(&self, channel: &dyn Playback) -> bool {
        channel.finished() && self.position_us == self.format.length_us
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Lost(Option<u64>);

    impl Speaker for Lost {
        fn append(&mut self, _: &[i16]) -> io::Result<()> {
            Ok(())
        }
        fn consumed(&self) -> io::Result<u64> {
            self.0.ok_or(io::ErrorKind::BrokenPipe.into())
        }
        fn pause(&mut self, _: bool) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn device_loss_preserves_the_playhead_and_buffered_limit() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut clock = Clock::new(200_000, Some(48_000), start).unwrap();
        clock.extend(200_000, 320_000, start).unwrap();
        let mut track = Track {
            clock,
            speaker: Some(Box::new(Lost(Some(2400)))),
            until: 320_000,
        };
        assert_eq!(track.advance(at(50)).unwrap(), 250_000);
        track.speaker = Some(Box::new(Lost(None)));
        track.pause(true, at(55)).unwrap();
        assert!(track.speaker.is_none());
        assert_eq!(track.advance(at(100)).unwrap(), 250_000);
        track.pause(false, at(150)).unwrap();
        assert_eq!(track.advance(at(160)).unwrap(), 260_000);
        assert_eq!(track.advance(at(700)).unwrap(), 320_000);
    }
}
