//! One active decoder and one replaceable request. Loading a retained clip
//! never blocks message delivery, call setup or another picture request.
use super::clip::Playback;
use super::drive::{Display, Player};
use crate::link::{ChatId, ClipState, FileProblem, Tell};
use crate::runtime::Output;
use std::io;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

type ReadClip = Box<dyn FnOnce() -> Result<Zeroizing<Vec<u8>>, FileProblem> + Send>;

#[derive(Default)]
struct Control {
    stop: bool,
    output: Option<super::output::Control>,
    muted: bool,
    format: Option<(u32, bool)>,
    paused: bool,
    deaf: bool,
    seek: Option<u32>,
    shown: Option<u64>,
    settled: bool,
    state: Option<ClipState>,
    frame: Option<Display>,
}

struct Job {
    play: u64,
    control: Arc<Mutex<Control>>,
    load: ReadClip,
}

struct Running {
    control: Arc<Mutex<Control>>,
    task: JoinHandle<Result<(), FileProblem>>,
}

/// Keep the replacement separate until the previous decoder has closed.
/// Controls always apply to the currently selected play ID.
#[derive(Default)]
pub(in crate::runtime) struct Clips {
    current: Option<(ChatId, u64, Arc<Mutex<Control>>)>,
    queued: Option<Job>,
    running: Option<Running>,
    deaf: bool,
}

impl Drop for Clips {
    fn drop(&mut self) {
        self.clear();
    }
}

impl Clips {
    pub(in crate::runtime) fn clear(&mut self) {
        self.current = None;
        self.queued = None;
        if let Some(running) = &self.running {
            if let Ok(mut c) = running.control.lock() {
                c.stop = true;
                if let Some(output) = c.output.take() {
                    output.stop();
                }
            }
            running.task.thread().unpark();
        }
    }

    pub(in crate::runtime) fn close(&mut self, play: u64) {
        if self.current.as_ref().is_some_and(|(_, p, _)| *p == play) {
            self.clear();
        }
    }

    pub(in crate::runtime) fn open_chat(&mut self, chat: ChatId) {
        if self.current.as_ref().is_some_and(|(id, _, _)| *id != chat) {
            self.clear();
        }
    }

    pub(in crate::runtime) fn open(
        &mut self,
        chat: ChatId,
        play: u64,
        muted: bool,
        load: ReadClip,
    ) {
        self.clear();
        let control = Arc::new(Mutex::new(Control {
            deaf: self.deaf,
            muted,
            ..Control::default()
        }));
        self.current = Some((chat, play, control.clone()));
        self.queued = Some(Job {
            play,
            control,
            load,
        });
    }

    fn change(&self, play: Option<u64>, update: impl FnOnce(&mut Control)) {
        let Some((_, id, state)) = &self.current else {
            return;
        };
        if play.is_some_and(|p| p != *id) {
            return;
        }
        if let Ok(mut control) = state.lock() {
            let previous = (control.paused, control.muted || control.deaf);
            update(&mut control);
            if let Some(output) = &control.output
                && previous != (control.paused, control.muted || control.deaf)
            {
                output.set(control.paused, control.muted || control.deaf);
            }
            control.settled = false;
        }
        if let Some(job) = &self.running {
            job.task.thread().unpark();
        }
    }

    pub(in crate::runtime) fn set(&self, play: u64, paused: bool, muted: bool) {
        self.change(Some(play), |c| {
            c.paused = paused;
            c.muted = muted;
        });
    }
    pub(in crate::runtime) fn ringing(&self) {
        self.change(None, |c| c.paused = true);
    }
    pub(in crate::runtime) fn deafen(&mut self, deaf: bool) {
        self.deaf = deaf;
        self.change(None, |c| c.deaf = deaf);
    }
    pub(in crate::runtime) fn seek(&self, play: u64, to_ms: u32) {
        self.change(Some(play), |c| {
            if let Some(discarded) = c.frame.take() {
                c.shown = Some(discarded.frame);
            }
            c.state = None;
            if let Some(output) = c.output.take() {
                output.stop();
            }
            c.seek = Some(to_ms);
        });
    }
    pub(in crate::runtime) fn shown(&self, play: u64, frame: u64) {
        self.change(Some(play), |c| c.shown = Some(frame));
    }

    pub(in crate::runtime) fn poll(&mut self, out: &Output) -> bool {
        if self.running.as_ref().is_some_and(|r| r.task.is_finished()) {
            let job = self.running.take().unwrap();
            let result = job.task.join().unwrap_or(Err(FileProblem::Preview));
            if let Some((_, play, current)) = &self.current
                && Arc::ptr_eq(&job.control, current)
            {
                let play = *play;
                self.deliver(out);
                let state = match result {
                    Ok(()) => ClipState::Ended,
                    Err(why) => ClipState::Failed(why),
                };
                self.current = None;
                out.emit(Tell::Clip { play, state });
            }
        }
        if self.running.is_none()
            && let Some(Job {
                play,
                control,
                load,
            }) = self.queued.take()
        {
            let channel = control.clone();
            match thread::Builder::new().spawn(move || {
                let bytes = load()?;
                if channel.lock().map_err(|_| FileProblem::Preview)?.stop {
                    return Ok(());
                }
                #[cfg(target_os = "macos")]
                use super::mac as native;
                #[cfg(windows)]
                use super::windows as native;
                native::play(&bytes, |wire| render(wire, &channel))
                    .map_err(|_| FileProblem::Preview)
            }) {
                Ok(task) => self.running = Some(Running { control, task }),
                Err(_) => {
                    self.current = None;
                    out.emit(Tell::Clip {
                        play,
                        state: ClipState::Failed(FileProblem::Busy),
                    });
                }
            }
        }
        if self.current.is_some() {
            self.deliver(out)
        } else {
            self.running.is_some()
        }
    }

    fn deliver(&self, out: &Output) -> bool {
        let Some((_, play, control)) = &self.current else {
            return false;
        };
        let Ok(mut c) = control.lock() else {
            return true;
        };
        let (state, display, idle) = (c.state.take(), c.frame.take(), c.settled);
        let format = c.format.take();
        drop(c);
        if let Some((length_ms, sound)) = format {
            out.emit(Tell::ClipFormat {
                play: *play,
                length_ms,
                sound,
            });
        }
        if let Some(Display {
            frame,
            at_ms,
            picture,
        }) = display
        {
            out.emit(Tell::ClipFrame {
                play: *play,
                frame,
                at_ms,
                picture,
            });
        }
        if let Some(state) = state {
            out.emit(Tell::Clip { play: *play, state });
        }
        !idle
    }
}

fn lock(control: &Mutex<Control>) -> io::Result<std::sync::MutexGuard<'_, Control>> {
    control.lock().map_err(|_| io::ErrorKind::Other.into())
}

fn attach(
    control: &Mutex<Control>,
    sound: crate::picture::playing::Sound,
    reply: Option<Instant>,
) -> Option<Box<dyn super::drive::Speaker>> {
    let (out, sink) = super::output::open(sound, reply)?;
    let mut c = control.lock().ok()?;
    if c.stop || c.seek.is_some() {
        return None;
    }
    out.set(c.paused, c.deaf || c.muted);
    c.output = Some(out);
    Some(sink)
}

fn render(wire: &mut dyn Playback, control: &Mutex<Control>) -> io::Result<()> {
    let format = wire.format();
    lock(control)?.format = Some((format.length_us.div_ceil(1000), format.sound.is_some()));
    let mut player = Player::new(format);
    let mut reported = None;
    loop {
        let (paused, seek, shown) = {
            let mut c = lock(control)?;
            if c.stop {
                return Ok(());
            }
            (c.paused, c.seek.take(), c.shown.take())
        };
        if let Some(frame) = shown {
            player.shown(frame);
        }
        if let Some(to_ms) = seek {
            player.seek(wire, to_ms);
        }
        player.pause(paused, Instant::now())?;
        let answered = wire.pump()?;
        {
            let c = lock(control)?;
            if c.stop {
                return Ok(());
            }
            if c.seek.is_some() {
                continue;
            }
            if paused != c.paused {
                let pause = c.paused;
                drop(c);
                player.pause(pause, Instant::now())?;
            }
        }
        let reply = wire.next_deadline();
        player.advance(wire, Instant::now(), |sound| attach(control, sound, reply))?;
        let mut c = lock(control)?;
        if c.stop {
            return Ok(());
        }
        if c.seek.is_some() || paused != c.paused {
            continue;
        }
        if let Some(display) = player.display() {
            c.frame = Some(display);
        }
        let at_ms = player.at_ms();
        let state = if paused {
            ClipState::Paused { at_ms }
        } else {
            ClipState::Playing {
                at_ms,
                waiting: player.waiting(),
            }
        };
        let report = match (reported, state) {
            (
                Some(ClipState::Playing {
                    at_ms: a,
                    waiting: x,
                }),
                ClipState::Playing {
                    at_ms: b,
                    waiting: y,
                },
            ) => x != y || a.abs_diff(b) >= 100 || seek.is_some(),
            _ => reported != Some(state),
        };
        if report {
            reported = Some(state);
            c.state = Some(state);
        }
        if player.ended(wire) {
            return Ok(());
        }
        c.settled = paused && !answered && c.shown.is_none();
        let idle = c.settled;
        drop(c);
        if idle {
            thread::park();
        } else if !answered {
            thread::park_timeout(Duration::from_millis(5));
        }
    }
}
