//! Output runs independently of decoder reads. A pause, mute or close must
//! reach the device even when the helper has not answered its last request.
use super::drive::Speaker;
use crate::picture::playing::Sound;
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
mod mac;
#[cfg(windows)]
mod windows;

// Two seconds of stereo PCM at the highest supported rate. This covers the
// decoder's lookahead, the outstanding replies and the current step.
const MAX_SAMPLES: usize = 2 * 48_000 * 2;
const POLL: Duration = Duration::from_millis(5);
const STALL: Duration = Duration::from_secs(2);

trait Device {
    fn silence(&mut self, muted: bool) -> io::Result<()>;
    fn pause(&mut self, paused: bool) -> io::Result<()>;
    /// Submitted frames still queued for playback, excluding underrun silence.
    fn pending(&self) -> io::Result<u64>;
    /// Return the number of interleaved samples accepted without waiting.
    fn write(&mut self, pcm: &[i16]) -> io::Result<usize>;
}

#[derive(Default)]
struct State {
    samples: VecDeque<i16>,
    played: u64,
    // Both the presentation clock and the call controls can hold playback.
    clock_paused: bool,
    paused: bool,
    muted: bool,
    stopped: bool,
    failed: bool,
    polling: Option<Instant>,
}

#[derive(Clone)]
pub(super) struct Control {
    state: Arc<Mutex<State>>,
    worker: Thread,
}

impl Control {
    fn update(&self, change: impl FnOnce(&mut State)) {
        if let Ok(mut state) = self.state.lock() {
            change(&mut state);
        }
        self.worker.unpark();
    }

    pub fn set(&self, paused: bool, muted: bool) {
        self.update(|s| {
            s.paused = paused;
            s.muted = muted;
        });
    }

    pub fn stop(&self) {
        self.update(|s| {
            s.stopped = true;
            s.samples.clear();
        });
    }
}

// A native close can outlive playback. Allow a replacement to open while the
// old stream closes. A rapid third seek waits briefly for either device.
struct Slots {
    used: Mutex<u8>,
    available: Condvar,
}

static OUTPUTS: Slots = Slots::new();

struct Slot(&'static Slots);

impl Slots {
    const fn new() -> Self {
        Self {
            used: Mutex::new(0),
            available: Condvar::new(),
        }
    }

    fn reserve(&'static self, limit: Duration) -> Option<Slot> {
        let used = self.used.lock().ok()?;
        let (mut used, _) = self
            .available
            .wait_timeout_while(used, limit, |n| *n >= 2)
            .ok()?;
        if *used >= 2 {
            return None;
        }
        *used += 1;
        Some(Slot(self))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Ok(mut used) = self.0.used.lock() {
            *used -= 1;
            self.0.available.notify_one();
        }
    }
}

struct Sink {
    control: Control,
    task: JoinHandle<()>,
    channels: usize,
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.control.stop();
    }
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

impl Speaker for Sink {
    fn append(&mut self, pcm: &[i16]) -> io::Result<()> {
        {
            let mut s = self.control.state.lock().map_err(|_| invalid())?;
            if !pcm.len().is_multiple_of(self.channels) || pcm.len() > MAX_SAMPLES - s.samples.len()
            {
                return Err(invalid());
            }
            if !s.stopped {
                s.samples.extend(pcm);
            }
        }
        self.control.worker.unpark();
        Ok(())
    }

    fn consumed(&self) -> io::Result<u64> {
        let s = self.control.state.lock().map_err(|_| invalid())?;
        if s.failed
            || (self.task.is_finished() && !s.stopped)
            || s.polling.is_some_and(|t| t.elapsed() > 2 * STALL)
        {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(s.played)
    }

    fn pause(&mut self, paused: bool) -> io::Result<()> {
        self.control.update(|s| s.clock_paused = paused);
        Ok(())
    }
}

pub(super) fn open(sound: Sound, reply: Option<Instant>) -> Option<(Control, Box<dyn Speaker>)> {
    if cfg!(test) {
        return None;
    }
    #[cfg(target_os = "macos")]
    use mac::Output;
    #[cfg(windows)]
    use windows::Output;
    spawn(sound, reply, move || Output::open(sound))
}

fn spawn<D: Device>(
    sound: Sound,
    reply: Option<Instant>,
    open: impl FnOnce() -> Option<D> + Send + 'static,
) -> Option<(Control, Box<dyn Speaker>)> {
    if !matches!(sound.rate, 22_050 | 24_000 | 32_000 | 44_100 | 48_000)
        || !matches!(sound.channels, 1 | 2)
    {
        return None;
    }
    let channels = usize::from(sound.channels);
    let state = Arc::new(Mutex::new(State {
        clock_paused: true,
        muted: true,
        ..State::default()
    }));
    let shared = state.clone();
    let (ready, wait) = mpsc::sync_channel(0);
    // Up to four replies can share a deadline. Leave time to drain large
    // frames after the decoder reader finishes waiting for audio.
    let now = Instant::now();
    let until = reply.map_or(now + STALL, |end| {
        (end - Duration::from_millis(500)).min(now + STALL)
    });
    let available = until.checked_duration_since(now)?;
    let slot = OUTPUTS.reserve(available.min(Duration::from_millis(500)))?;
    if Instant::now() >= until {
        return None;
    }
    let task = thread::Builder::new()
        .spawn(move || {
            let _slot = slot;
            let Some(mut device) = open() else { return };
            if ready.send(()).is_ok()
                && play(&mut device, &shared, channels).is_err()
                && let Ok(mut s) = shared.lock()
            {
                s.failed = true;
            }
        })
        .ok()?;
    wait.recv_timeout(until.checked_duration_since(Instant::now())?)
        .ok()?;
    let control = Control {
        state,
        worker: task.thread().clone(),
    };
    let sink = Sink {
        control: control.clone(),
        task,
        channels,
    };
    Some((control, Box::new(sink)))
}

fn play(device: &mut impl Device, state: &Mutex<State>, channels: usize) -> io::Result<()> {
    let mut started = false;
    let mut volume = None;
    let mut submitted = 0u64;
    let mut progress = Instant::now();
    // Up to 480 stereo frames per write. Keep device calls outside the lock.
    let mut block = [0i16; 480 * 2];
    loop {
        let (paused, muted, count, played) = {
            let mut s = state.lock().map_err(|_| invalid())?;
            s.polling = Some(Instant::now());
            if s.stopped {
                return Ok(());
            }
            let n = s.samples.len().min(block.len());
            for (dst, src) in block[..n].iter_mut().zip(s.samples.iter()) {
                *dst = *src;
            }
            (s.paused || s.clock_paused, s.muted, n, s.played)
        };
        if volume != Some(muted) {
            device.silence(muted)?;
            volume = Some(muted);
        }
        if paused || (count == 0 && played == submitted) {
            if started {
                device.pause(true)?;
                started = false;
            }
            state.lock().map_err(|_| invalid())?.polling = None;
            thread::park();
            progress = Instant::now();
            continue;
        }
        let done = submitted
            .checked_sub(device.pending()?)
            .ok_or_else(invalid)?;
        // A clock discontinuity must never move the presentation time backward.
        // Leave the previous position in place until the device catches up.
        if done > played {
            progress = Instant::now();
            let mut s = state.lock().map_err(|_| invalid())?;
            if !s.clock_paused && !s.paused {
                s.played = done;
            }
        } else if progress.elapsed() > STALL {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if count > 0 {
            let written = device.write(&block[..count])?;
            if written > count || !written.is_multiple_of(channels) {
                return Err(invalid());
            }
            if written != 0 {
                let mut s = state.lock().map_err(|_| invalid())?;
                if s.stopped {
                    return Ok(());
                }
                s.samples.drain(..written);
                submitted = submitted
                    .checked_add((written / channels) as u64)
                    .ok_or_else(invalid)?;
                // Fill available device space before waiting. A scheduler tick
                // can be longer than a block of stereo audio.
                continue;
            }
        }
        if !started && submitted > done {
            // Recheck the controls after opening or filling the device.
            let s = state.lock().map_err(|_| invalid())?;
            if s.stopped || s.paused || s.clock_paused || s.muted != muted {
                continue;
            }
            drop(s);
            device.pause(false)?;
            started = true;
            progress = Instant::now();
        }
        thread::park_timeout(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[derive(Debug, PartialEq)]
    enum Event {
        Mute(bool),
        Pause(bool),
        Samples(usize),
        Closed,
    }

    struct Stream {
        pending: Arc<AtomicU64>,
        events: mpsc::Sender<Event>,
    }

    impl Device for Stream {
        fn silence(&mut self, muted: bool) -> io::Result<()> {
            self.events.send(Event::Mute(muted)).unwrap();
            Ok(())
        }

        fn pause(&mut self, paused: bool) -> io::Result<()> {
            self.events.send(Event::Pause(paused)).unwrap();
            Ok(())
        }

        fn pending(&self) -> io::Result<u64> {
            Ok(self.pending.load(Ordering::Acquire))
        }

        fn write(&mut self, pcm: &[i16]) -> io::Result<usize> {
            let count = pcm.len().min(160);
            self.pending
                .fetch_add((count / 2) as u64, Ordering::Release);
            self.events.send(Event::Samples(count)).unwrap();
            Ok(count)
        }
    }

    impl Drop for Stream {
        fn drop(&mut self) {
            let _ = self.events.send(Event::Closed);
        }
    }

    const STEREO: Sound = Sound {
        rate: 48_000,
        channels: 2,
    };

    #[test]
    fn call_controls_reach_output_without_another_decoder_reply() {
        let pending = Arc::new(AtomicU64::new(0));
        let (events, rx) = mpsc::channel();
        let stream = Stream {
            pending: pending.clone(),
            events,
        };
        let (control, mut sink) = spawn(STEREO, None, move || Some(stream)).unwrap();
        let next = || rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Start muted. An audio frame consists of both channel samples.
        control.set(false, true);
        sink.append(&[1; 320]).unwrap();
        assert_eq!(next(), Event::Mute(true));
        assert_eq!(sink.consumed().unwrap(), 0);
        sink.pause(false).unwrap();
        assert_eq!(next(), Event::Samples(160));
        assert_eq!(next(), Event::Samples(160));
        assert_eq!(next(), Event::Pause(false));
        control.set(false, false);
        assert_eq!(next(), Event::Mute(false));
        control.set(true, true);
        assert_eq!(next(), Event::Mute(true));
        assert_eq!(next(), Event::Pause(true));

        // A paused presentation clock still owns the pause after a call ends.
        sink.pause(true).unwrap();
        pending.store(80, Ordering::Release);
        control.set(false, false);
        assert_eq!(next(), Event::Mute(false));
        assert_eq!(sink.consumed().unwrap(), 0);
        sink.pause(false).unwrap();
        assert_eq!(next(), Event::Pause(false));
        assert_eq!(sink.consumed().unwrap(), 80);
        pending.store(0, Ordering::Release);
        assert_eq!(next(), Event::Pause(true));
        assert_eq!(sink.consumed().unwrap(), 160);

        // A seek or close cancels the device without waiting for the producer.
        control.stop();
        assert_eq!(next(), Event::Closed);
        drop(sink);
    }

    #[test]
    fn rapid_seek_waits_for_an_output_without_exceeding_the_limit() {
        static POOL: Slots = Slots::new();
        let first = POOL.reserve(Duration::ZERO).unwrap();
        let second = POOL.reserve(Duration::ZERO).unwrap();
        assert!(POOL.reserve(Duration::ZERO).is_none());
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            drop(first);
        });
        let next = POOL.reserve(Duration::from_secs(1)).unwrap();
        release.join().unwrap();
        assert!(POOL.reserve(Duration::from_millis(2)).is_none());
        drop((next, second));
        assert_eq!(*POOL.used.lock().unwrap(), 0);
    }

    #[test]
    fn closing_a_clip_does_not_wait_for_the_device() {
        struct SlowClose(mpsc::Receiver<()>, mpsc::Sender<()>);
        impl Drop for SlowClose {
            fn drop(&mut self) {
                let _ = self.0.recv_timeout(Duration::from_secs(3));
                let _ = self.1.send(());
            }
        }
        impl Device for SlowClose {
            fn silence(&mut self, _: bool) -> io::Result<()> {
                Ok(())
            }
            fn pause(&mut self, _: bool) -> io::Result<()> {
                Ok(())
            }
            fn pending(&self) -> io::Result<u64> {
                Ok(0)
            }
            fn write(&mut self, _: &[i16]) -> io::Result<usize> {
                Ok(0)
            }
        }

        let (release, wait) = mpsc::channel();
        let (closed, done) = mpsc::channel();
        let (out, check) = mpsc::channel();
        let job = thread::spawn(move || {
            let device = SlowClose(wait, closed);
            let (_, sink) = spawn(STEREO, None, move || Some(device)).unwrap();
            drop(sink);
            let _ = out.send(());
        });
        check.recv_timeout(Duration::from_secs(1)).unwrap();
        release.send(()).unwrap();
        done.recv_timeout(Duration::from_secs(1)).unwrap();
        job.join().unwrap();
    }

    #[test]
    fn queue_rejects_split_frames_and_excess_input() {
        let (tx, _rx) = mpsc::channel();
        let stream = Stream {
            pending: Arc::default(),
            events: tx,
        };
        let (control, mut sink) = spawn(STEREO, None, move || Some(stream)).unwrap();
        assert!(sink.append(&[1]).is_err());
        sink.append(&vec![0; MAX_SAMPLES]).unwrap();
        assert!(sink.append(&[1, 2]).is_err());
        control.stop();
    }

    #[test]
    fn decoder_deadline_limits_audio_startup() {
        let reply = Instant::now() + Duration::from_millis(400);
        let (opened, check) = mpsc::channel();
        let silent = spawn(STEREO, Some(reply), move || {
            let _ = opened.send(());
            None::<Stream>
        });
        assert!(silent.is_none());
        assert_eq!(check.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn an_unavailable_device_selects_the_silent_clock() {
        assert!(spawn(STEREO, None, || None::<Stream>).is_none());
        let invalid = Sound {
            channels: 3,
            ..STEREO
        };
        assert!(spawn(invalid, None, || -> Option<Stream> { panic!() }).is_none());
    }
}
