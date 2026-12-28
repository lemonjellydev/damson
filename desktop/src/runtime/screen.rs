//! A screen is offered inside one live call. Capture waits for the viewer.
//! Keep at most one decode or unpresented frame in flight per viewer.
use super::{Output, files};
use crate::link::{Ask, CallId, Casting, Picture, ScreenOffer, Sharing, Tell};
use damson_core::voice::{
    Samples,
    screen::{MAX_PICTURE, Screen, View},
};
use damson_transport::{
    Session,
    voice::{CallId as Token, PICTURE_INTERVAL},
};
use files::decoder::ViewDecoder;
use std::io;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

const SEND: Duration = Duration::from_secs(2);
/// Target sizes of a shared picture. A larger one shows more detail, a
/// smaller one arrives sooner. Crowded pictures can exceed the target.
const TARGETS: [usize; 3] = [8 * 1024, 16 * 1024, 32 * 1024];
/// A picture that takes longer reduces the detail of the following ones.
const SLOW: Duration = Duration::from_millis(350);
/// Quick pictures in a row before the detail increases again.
const QUICK: u8 = 3;

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
use mac::Capture;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::Capture;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Selection {
    Pending,
    Ready,
    Canceled,
    Failed,
}

#[cfg(any(test, windows))]
impl Selection {
    /// State after the capture has ended. A share or source that closes also
    /// interrupts pending system calls, so their errors are not a failure.
    fn ended(failed: bool, closed: bool) -> Self {
        if failed && !closed {
            Self::Failed
        } else {
            Self::Canceled
        }
    }
}

/// How waiting for a system operation ended.
#[cfg(any(test, windows))]
#[derive(Debug, Eq, PartialEq)]
enum Wait {
    Done,
    /// Nobody needs the result any more. The capture itself still works.
    Unneeded,
    Late,
}

/// The caller cancels an operation that is not done.
#[cfg(any(test, windows))]
fn wait<E>(
    limit: Duration,
    needed: impl Fn() -> bool,
    mut pending: impl FnMut() -> Result<bool, E>,
) -> Result<Wait, E> {
    let start = Instant::now();
    while pending()? {
        if !needed() {
            return Ok(Wait::Unneeded);
        }
        if start.elapsed() > limit {
            return Ok(Wait::Late);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(Wait::Done)
}

/// Follows the uplink by the time that whole pictures take.
struct Detail {
    step: usize,
    quick: u8,
}

impl Default for Detail {
    fn default() -> Self {
        Self { step: 1, quick: 0 }
    }
}

impl Detail {
    fn target(&self) -> usize {
        TARGETS[self.step]
    }

    fn sent(&mut self, bytes: usize, took: Duration) {
        if took > SLOW {
            self.step = self.step.saturating_sub(1);
            self.quick = 0;
        } else if took * 2 > SLOW {
            self.quick = 0;
        } else if bytes * 2 > self.target() {
            // Twice the size would still arrive in time. A picture far below
            // the target shows all its detail already.
            self.quick += 1;
            if self.quick == QUICK {
                self.step = (self.step + 1).min(TARGETS.len() - 1);
                self.quick = 0;
            }
        }
    }
}

struct Sender {
    capture: Capture,
    detail: Detail,
    /// Size of the picture on its way.
    size: usize,
    audio: bool,
    viewer: Option<View>,
    wanted: bool,
    next: Instant,
    buffer: Vec<u8>,
}

struct Reading {
    view: View,
    decoded: Receiver<Option<Picture>>,
}

#[derive(Default)]
pub(super) struct Screens {
    state: Sharing,
    reported: Option<Sharing>,
    sender: Option<Sender>,
    share: u32,
    watch: u32,
    viewer: Option<View>,
    decoder: Option<ViewDecoder>,
    reading: Option<Reading>,
    frame: u64,
    waiting: bool,
}

pub(super) struct Channel<'a> {
    pub call: CallId,
    pub token: Token,
    pub session: &'a mut Session,
    pub out: &'a Output,
}

impl Channel<'_> {
    fn send(&mut self, packet: Screen) -> io::Result<bool> {
        self.session
            .screen(self.token, packet, Instant::now() + SEND)
    }
}

impl Screens {
    pub fn connected(&mut self, call: CallId, available: bool, out: &Output) {
        self.state.available = available;
        self.report(call, out);
    }
    fn report(&mut self, call: CallId, out: &Output) {
        if self.reported != Some(self.state) {
            self.reported = Some(self.state);
            out.emit(Tell::Sharing {
                call,
                state: self.state,
            });
        }
    }

    pub fn command(&mut self, channel: &mut Channel<'_>, ask: Ask) -> io::Result<()> {
        if !self.state.available {
            return Ok(());
        }
        let call = channel.call;
        match ask {
            Ask::StartSharing { owner, audio, .. }
                if self.sender.is_none() && channel.out.audio.sharing(call) =>
            {
                self.sender = Capture::choose(owner, audio).map(|capture| {
                    let detail = Detail::default();
                    capture.target(detail.target());
                    Sender {
                        capture,
                        detail,
                        size: 0,
                        audio,
                        viewer: None,
                        wanted: false,
                        next: Instant::now(),
                        buffer: vec![0; MAX_PICTURE],
                    }
                });
                self.state.local = if self.sender.is_some() {
                    Casting::Choosing
                } else {
                    Casting::Failed
                };
            }
            Ask::StopSharing(_) => self.stop(channel, false)?,
            Ask::WatchScreen { share, watch, .. }
                if self.state.remote.is_some_and(|s| s.id == share) =>
            {
                if watch {
                    self.state.watching = true;
                    self.state.view_failed = false;
                    self.request(channel)?;
                } else {
                    self.leave(channel, false)?;
                }
            }
            Ask::ScreenShown { share, frame, .. } if self.waiting && self.frame == frame => {
                if let Some(view) = self.viewer.filter(|v| v.share == share) {
                    self.waiting = false;
                    channel.send(Screen::Next(view))?;
                }
            }
            _ => {}
        }
        self.report(call, channel.out);
        Ok(())
    }

    /// Ask for the view that the user wants. While a picture of an earlier
    /// view is still being decoded, or the rate limit applies, `pump` retries.
    fn request(&mut self, c: &mut Channel<'_>) -> io::Result<()> {
        if !self.state.watching || self.viewer.is_some() || self.reading.is_some() {
            return Ok(());
        }
        let (Some(offer), Some(watch)) = (self.state.remote, self.watch.checked_add(1)) else {
            self.state.watching = false;
            return Ok(());
        };
        let view = View {
            share: offer.id,
            watch,
        };
        if c.send(Screen::Watch(view))? {
            self.watch = watch;
            self.viewer = Some(view);
        }
        Ok(())
    }

    fn stop(&mut self, c: &mut Channel<'_>, failed: bool) -> io::Result<()> {
        self.sender = None;
        let live = matches!(self.state.local, Casting::Live { .. });
        self.state.local = if failed {
            Casting::Failed
        } else {
            Casting::Off
        };
        if live {
            c.send(Screen::Stop { share: self.share })?;
        }
        Ok(())
    }
    fn reset_view(&mut self, call: CallId, out: &Output) {
        self.viewer = None;
        self.decoder = None;
        self.waiting = false;
        self.state.watching = false;
        self.state.view_failed = false;
        out.audio.screen_sound(call, None);
    }
    fn leave(&mut self, c: &mut Channel<'_>, failed: bool) -> io::Result<()> {
        let view = self.viewer;
        self.reset_view(c.call, c.out);
        self.state.view_failed = failed;
        if let Some(view) = view {
            c.send(Screen::Leave(view))?;
        }
        Ok(())
    }

    pub fn receive(&mut self, call: CallId, out: &Output, packet: Screen) {
        match packet {
            Screen::Offer { share, audio } => {
                self.reset_view(call, out);
                self.state.remote = Some(ScreenOffer { id: share, audio });
                self.watch = 0;
            }
            Screen::Stop { .. } => {
                self.reset_view(call, out);
                self.state.remote = None;
            }
            Screen::Watch(view) => {
                if let Some(active) = &mut self.sender {
                    active.viewer = Some(view);
                    active.wanted = true;
                    active.capture.watch(true);
                    self.state.local = Casting::Live {
                        audio: active.audio,
                        viewer: true,
                    };
                }
            }
            Screen::Leave(_) => {
                if let Some(active) = &mut self.sender {
                    active.viewer = None;
                    active.wanted = false;
                    active.capture.watch(false);
                    active.buffer.fill(0);
                    self.state.local = Casting::Live {
                        audio: active.audio,
                        viewer: false,
                    };
                }
            }
            Screen::Next(view) => {
                if let Some(active) = self.sender.as_mut().filter(|s| s.viewer == Some(view)) {
                    active.wanted = true;
                }
            }
            Screen::Sound(view, data) if self.viewer == Some(view) => {
                out.audio.screen_sound(call, Some(data))
            }
            _ => {}
        }
        self.report(call, out);
    }

    pub fn picture(&mut self, view: View, data: Vec<u8>) {
        if self.viewer != Some(view) || self.reading.is_some() {
            return;
        }
        if self.decoder.is_none() {
            self.decoder = ViewDecoder::open();
        }
        let decoded = ViewDecoder::request(self.decoder.as_ref(), data);
        self.reading = Some(Reading { view, decoded });
    }

    pub fn picture_sent(&mut self, took: Duration) {
        if let Some(s) = &mut self.sender {
            s.detail.sent(s.size, took);
            s.capture.target(s.detail.target());
        }
    }

    fn display(&mut self, c: &mut Channel<'_>) -> io::Result<()> {
        let Some(read) = &self.reading else {
            return Ok(());
        };
        let result = match read.decoded.try_recv() {
            Err(TryRecvError::Empty) => return Ok(()),
            Err(TryRecvError::Disconnected) => None,
            Ok(outcome) => outcome,
        };
        let view = read.view;
        self.reading = None;
        if self.viewer != Some(view) {
            return Ok(());
        }
        let (Some(picture), Some(frame)) = (result, self.frame.checked_add(1)) else {
            self.leave(c, true)?;
            return Ok(());
        };
        self.frame = frame;
        self.waiting = true;
        c.out.emit(Tell::ScreenFrame {
            call: c.call,
            share: view.share,
            frame,
            picture,
        });
        Ok(())
    }

    pub fn pump(&mut self, c: &mut Channel<'_>) -> io::Result<()> {
        self.display(c)?;
        if c.session.picture_stalled(c.token) {
            self.leave(c, true)?;
        }
        self.request(c)?;
        if self.sender.is_some() {
            if !c.out.audio.sharing(c.call) {
                self.stop(c, false)?;
            } else {
                self.transmit(c)?;
            }
        }
        self.report(c.call, c.out);
        Ok(())
    }

    fn transmit(&mut self, c: &mut Channel<'_>) -> io::Result<()> {
        let Some(s) = &mut self.sender else {
            return Ok(());
        };
        match s.capture.selection() {
            Selection::Pending => return Ok(()),
            Selection::Failed => return self.stop(c, true),
            Selection::Canceled => return self.stop(c, false),
            Selection::Ready => {}
        }
        if self.state.local == Casting::Choosing {
            let Some(share) = self.share.checked_add(1) else {
                return self.stop(c, true);
            };
            let audio = s.audio;
            if !c.send(Screen::Offer { share, audio })? {
                return Ok(());
            }
            self.share = share;
            self.state.local = Casting::Live {
                audio: s.audio,
                viewer: false,
            };
            return Ok(());
        }
        let Some(view) = s.viewer else { return Ok(()) };
        if s.audio
            && let Some(data) = s.capture.sound()
            && c.out.audio.sharing(c.call)
        {
            c.send(Screen::Sound(view, data))?;
        }
        if s.wanted && Instant::now() >= s.next {
            let len = s.capture.picture(&mut s.buffer);
            if len > s.buffer.len() {
                return self.stop(c, true);
            }
            if len != 0 && c.out.audio.sharing(c.call) {
                let data = s.buffer[..len].to_vec();
                s.buffer[..len].fill(0);
                s.wanted = !c.session.picture(c.token, view, data)?;
                s.next = Instant::now() + PICTURE_INTERVAL;
                s.size = len;
            }
        }
        c.session.advance_picture(c.token, Instant::now() + SEND)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_follows_the_time_that_pictures_take() {
        let mut detail = Detail::default();
        let mut sent = |bytes, ms, times| {
            for _ in 0..times {
                detail.sent(bytes, Duration::from_millis(ms));
            }
            detail.target()
        };
        let [small, middle, large] = TARGETS;
        assert_eq!(sent(middle, 0, 0), middle);
        assert_eq!(sent(middle, 175, 2), middle);
        assert_eq!(sent(middle, 176, 1), middle, "twice the size is too much");
        assert_eq!(sent(middle, 175, 2), middle, "starts again");
        assert_eq!(sent(middle, 175, 1), large);
        assert_eq!(sent(large, 100, 9), large);
        assert_eq!(sent(large, 350, 9), large);
        assert_eq!(sent(large, 351, 1), middle);
        assert_eq!(sent(middle, 5000, 9), small);
        // These already show everything that a larger target could.
        assert_eq!(sent(small / 2, 50, 9), small);
        assert_eq!(sent(small, 50, 3), middle);
        assert!(TARGETS.is_sorted() && large <= MAX_PICTURE);
    }

    #[test]
    fn a_viewer_who_leaves_during_a_copy_is_not_a_failure() {
        const LIMIT: Duration = Duration::from_secs(60);
        let polls = std::cell::Cell::new(0);
        let pending = |until| {
            polls.set(0);
            let polls = &polls;
            move || {
                polls.set(polls.get() + 1);
                Ok::<_, ()>(polls.get() < until)
            }
        };
        assert_eq!(wait(LIMIT, || true, pending(3)), Ok(Wait::Done));
        assert_eq!(polls.get(), 3);
        // The viewer leaves during the third check.
        let watched = || polls.get() < 3;
        assert_eq!(wait(LIMIT, watched, pending(9)), Ok(Wait::Unneeded));
        assert_eq!(polls.get(), 3);
        // Leaving counts as leaving, even when the limit has passed as well.
        assert_eq!(
            wait(Duration::ZERO, || false, pending(9)),
            Ok(Wait::Unneeded)
        );
        // A copy that is ready needs no viewer.
        assert_eq!(wait(LIMIT, || false, pending(1)), Ok(Wait::Done));
        assert_eq!(
            wait(Duration::ZERO, || true, pending(u32::MAX)),
            Ok(Wait::Late)
        );
        assert_eq!(wait(LIMIT, || true, || Err("lost")), Err("lost"));
    }

    #[test]
    fn only_an_error_of_an_open_share_is_a_failure() {
        assert_eq!(Selection::ended(true, false), Selection::Failed);
        for (failed, closed) in [(true, true), (false, true), (false, false)] {
            assert_eq!(Selection::ended(failed, closed), Selection::Canceled);
        }
    }
}
