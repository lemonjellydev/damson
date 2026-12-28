//! Plays one received clip in the open conversation.
//!
//! The worker owns the encoded file, the clock and the sound. It sends the next
//! frame only after the current one is acknowledged, and this module
//! acknowledges a frame when a window has drawn it. A covered window or a row
//! that scrolled away therefore stops the frames while the sound continues.
//! Leaving the conversation closes the clip and releases its pixels.

use crate::Clip;
use crate::app::{App, Item, Page, item};
use crate::link::{Ask, ChatId, ClipState, FileProblem, Picture, RowId};
use crate::screens::Canvas;
use crate::windows::Place;
use slint::{Global, Image};

struct Open {
    chat: ChatId,
    row: RowId,
    play: u64,
    /// The last decision. The worker also pauses for a call, but only the user
    /// continues.
    pause: bool,
    /// What the worker reported.
    paused: bool,
    at_ms: u32,
    /// Zero until the format arrives.
    length_ms: u32,
    sound: bool,
    canvas: Canvas,
}

#[derive(Default)]
pub struct Clips {
    open: Option<Open>,
    /// Number of the last play. Answers to earlier ones are stale.
    plays: u64,
    /// Generation of the frames. Another number draws the clip again.
    frames: i32,
    /// Applies to every clip until Damson closes.
    muted: bool,
    /// The last failure, until that clip is played or saved.
    failed: Option<(ChatId, RowId, FileProblem)>,
    /// A play that ended by itself. The worker still holds its decoder.
    over: Option<u64>,
}

impl Clips {
    /// Play from the beginning. The worker replaces a clip that is still open.
    fn open(&mut self, chat: ChatId, row: RowId) -> Ask {
        self.forget(chat, row);
        self.plays += 1;
        self.frames = self.frames.wrapping_add(1);
        self.open = Some(Open {
            chat,
            row,
            play: self.plays,
            pause: false,
            paused: false,
            at_ms: 0,
            length_ms: 0,
            sound: false,
            canvas: Canvas::default(),
        });
        Ask::PlayClip {
            chat,
            row,
            play: self.plays,
            muted: self.muted,
        }
    }

    pub fn close(&mut self) -> Option<Ask> {
        self.open.take().map(|clip| Ask::CloseClip(clip.play))
    }

    /// Close a clip of any other conversation.
    fn stay(&mut self, chat: Option<ChatId>) -> Option<Ask> {
        let left = self.open.as_ref().is_some_and(|o| Some(o.chat) != chat);
        left.then(|| self.close()).flatten()
    }

    fn set(&self) -> Option<Ask> {
        self.open.as_ref().map(|clip| Ask::SetClip {
            play: clip.play,
            paused: clip.pause,
            muted: self.muted,
        })
    }

    fn run(&mut self, on: bool) -> Option<Ask> {
        self.open.as_mut()?.pause = !on;
        self.set()
    }

    fn mute(&mut self, on: bool) -> Option<Ask> {
        self.muted = on;
        self.set()
    }

    /// Show the new position without waiting for its frame.
    fn seek(&mut self, to_ms: u32) -> Option<Ask> {
        let clip = self.open.as_mut().filter(|o| o.length_ms > 0)?;
        clip.at_ms = to_ms.min(clip.length_ms);
        Some(Ask::SeekClip {
            play: clip.play,
            to_ms: clip.at_ms,
        })
    }

    /// Request the next frame, once for each one that was drawn.
    fn drawn(&mut self) -> Option<Ask> {
        let clip = self.open.as_mut()?;
        Some(Ask::ClipShown {
            play: clip.play,
            frame: clip.canvas.drawn()?,
        })
    }

    fn now(&mut self, play: u64) -> Option<&mut Open> {
        self.open.as_mut().filter(|o| o.play == play)
    }

    /// Returns whether the open clip changed.
    pub fn hear_format(&mut self, play: u64, length_ms: u32, sound: bool) -> bool {
        let clip = self.now(play);
        clip.map(|o| (o.length_ms, o.sound) = (length_ms, sound))
            .is_some()
    }

    /// Returns whether the open clip changed.
    pub fn hear(&mut self, play: u64, state: ClipState) -> bool {
        let Some(clip) = self.now(play) else {
            return false;
        };
        match state {
            ClipState::Opening => {}
            ClipState::Playing { at_ms, .. } => (clip.paused, clip.at_ms) = (false, at_ms),
            ClipState::Paused { at_ms } => {
                // A repeated report can be older than the last decision.
                clip.pause |= !clip.paused;
                (clip.paused, clip.at_ms) = (true, at_ms);
            }
            ClipState::Ended => self.end(None),
            ClipState::Failed(why) => self.end(Some(why)),
        }
        true
    }

    /// Returns whether the open clip changed. A frame with the wrong size ends it,
    /// because nothing would request the next one.
    pub fn hear_frame(&mut self, play: u64, frame: u64, at_ms: u32, picture: Picture) -> bool {
        let Some(clip) = self.now(play) else {
            return false;
        };
        clip.at_ms = at_ms;
        if clip.canvas.hear(frame, picture) {
            self.frames = self.frames.wrapping_add(1);
        } else {
            self.end(Some(FileProblem::Preview));
        }
        true
    }

    fn end(&mut self, why: Option<FileProblem>) {
        if let Some(clip) = self.open.take() {
            self.over = Some(clip.play);
            self.failed = why.map(|why| (clip.chat, clip.row, why));
        }
    }

    /// The row has to keep its controls while this is set.
    pub fn plays(&self, chat: ChatId, row: RowId) -> bool {
        let open = self.open.as_ref();
        open.is_some_and(|o| (o.chat, o.row) == (chat, row))
    }

    #[cfg(test)]
    pub fn playing(chat: ChatId, row: RowId) -> Self {
        let mut clips = Self::default();
        clips.open(chat, row);
        clips
    }

    #[cfg(test)]
    pub fn failing(chat: ChatId, row: RowId, why: FileProblem) -> Self {
        Self {
            failed: Some((chat, row, why)),
            ..Self::default()
        }
    }

    pub fn failed(&self, chat: ChatId, row: RowId) -> Option<FileProblem> {
        let failed = self.failed.filter(|f| (f.0, f.1) == (chat, row));
        failed.map(|(.., why)| why)
    }

    /// Another outcome replaces the failure of this clip.
    pub fn forget(&mut self, chat: ChatId, row: RowId) {
        self.failed.take_if(|f| (f.0, f.1) == (chat, row));
    }

    /// The newest frame for an area in physical pixels.
    pub fn draw(&self, width: usize, height: usize) -> Image {
        let Some(clip) = &self.open else {
            return Image::default();
        };
        // The area of a flat or narrow clip has another shape.
        let fits = (height as f32 * clip.canvas.shape()).round() as usize;
        clip.canvas.draw(width.min(fits))
    }
}

/// Minutes and seconds, with hours if needed.
pub fn time(ms: i32) -> String {
    let seconds = ms.max(0) / 1000;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

impl App {
    pub fn players(&self) -> [Clip<'_>; 2] {
        [Clip::get(&self.main), Clip::get(&self.chat)]
    }

    pub fn open_clip(&mut self, chat: &str, row: &str) {
        let (Some(Item::Chat(chat)), Ok(row)) = (item(chat), row.parse()) else {
            return;
        };
        if self.broken || self.current != Some(chat) {
            return;
        }
        let ask = self.talks.clips.borrow_mut().open(chat, RowId(row));
        self.ask(ask);
        self.show_clip();
        self.show_lines(false);
    }

    pub fn run_clip(&mut self, on: bool) {
        let ask = self.talks.clips.borrow_mut().run(on);
        self.ask(ask);
    }

    pub fn mute_clip(&mut self, on: bool) {
        let ask = self.talks.clips.borrow_mut().mute(on);
        self.ask(ask);
        self.show_clip();
    }

    pub fn seek_clip(&mut self, to_ms: i32) {
        let to_ms = u32::try_from(to_ms).unwrap_or_default();
        let ask = self.talks.clips.borrow_mut().seek(to_ms);
        self.ask(ask);
        self.show_clip();
    }

    pub fn clip_drawn(&mut self) {
        let ask = self.talks.clips.borrow_mut().drawn();
        self.ask(ask);
    }

    /// A clip stays open only with its conversation.
    pub fn leave_clip(&mut self) {
        let here = self.page == Page::Talk && self.place != Place::Closed;
        let chat = self.current.filter(|_| here);
        let ask = self.talks.clips.borrow_mut().stay(chat);
        if ask.is_some() {
            self.ask(ask);
            self.show_clip();
        }
    }

    pub fn show_clip(&mut self) {
        let over = self.talks.clips.borrow_mut().over.take();
        if over.is_some() {
            self.ask(over.map(Ask::CloseClip));
            // A failure adds a note to the row.
            self.show_lines(false);
        }
        let clips = self.talks.clips.borrow();
        let ms = |ms: u32| i32::try_from(ms).unwrap_or(i32::MAX);
        for (player, away) in self.players().iter().zip(self.away) {
            player.set_quiet(clips.muted);
            let Some(clip) = &clips.open else {
                player.set_row("".into());
                continue;
            };
            player.set_row(clip.row.0.to_string().into());
            player.set_playing(!clip.paused);
            player.set_length(ms(clip.length_ms));
            player.set_sound(clip.sound);
            // Drawing requests the next frame, so a window that nobody can see
            // must not draw.
            if !away {
                player.set_at(ms(clip.at_ms));
                player.set_picture_number(clips.frames);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::PictureFrame;

    const CHAT: ChatId = ChatId(3);
    const ROW: RowId = RowId(7);
    const PLAYS: ClipState = ClipState::Playing {
        at_ms: 500,
        waiting: false,
    };

    fn picture(width: u32, height: u32) -> Picture {
        let rgba = vec![90; (width * height * 4) as usize];
        let frames = vec![PictureFrame { delay_ms: 0, rgba }];
        Picture {
            width,
            height,
            frames,
        }
    }

    /// Plays a clip of ten seconds.
    fn playing() -> Clips {
        let mut clips = Clips::default();
        clips.open(CHAT, ROW);
        assert!(clips.hear_format(1, 10_000, true) && clips.hear(1, PLAYS));
        clips
    }

    fn set(play: u64, paused: bool, muted: bool) -> Option<Ask> {
        Some(Ask::SetClip {
            play,
            paused,
            muted,
        })
    }

    /// Whether it plays, and its position.
    fn now(clips: &Clips) -> Option<(bool, u32)> {
        clips.open.as_ref().map(|c| (!c.paused, c.at_ms))
    }

    #[test]
    fn every_play_has_its_own_number() {
        let mut clips = Clips::default();
        for play in 1..4 {
            let ask = clips.open(CHAT, ROW);
            assert!(
                ask == Ask::PlayClip {
                    chat: CHAT,
                    row: ROW,
                    play,
                    muted: false
                }
            );
        }
        // Late answers to an earlier play change nothing.
        for play in [0, 1, 2, 4] {
            assert!(!clips.hear_format(play, 10, true) && !clips.hear(play, ClipState::Ended));
            assert!(!clips.hear_frame(play, 1, 9, picture(8, 8)));
        }
        assert!(now(&clips) == Some((true, 0)) && clips.over.is_none());
        assert!(clips.drawn().is_none());
    }

    #[test]
    fn a_muted_clip_starts_without_sound() {
        let mut clips = playing();
        assert!(clips.mute(true) == set(1, false, true));
        assert!(clips.close() == Some(Ask::CloseClip(1)));
        assert!(clips.mute(false).is_none() && clips.mute(true).is_none());
        let ask = clips.open(CHAT, RowId(8));
        assert!(matches!(
            ask,
            Ask::PlayClip {
                play: 2,
                muted: true,
                ..
            }
        ));
    }

    #[test]
    fn only_the_user_continues_a_clip_that_a_call_paused() {
        let mut clips = playing();
        assert!(clips.hear(1, ClipState::Paused { at_ms: 800 }));
        assert_eq!(now(&clips), Some((false, 800)));
        assert!(clips.mute(true) == set(1, true, true), "stays paused");
        assert!(clips.run(true) == set(1, false, true));
        assert_eq!(now(&clips), Some((false, 800)), "until the worker plays");
        clips.hear(1, PLAYS);
        assert_eq!(now(&clips), Some((true, 500)));
    }

    #[test]
    fn a_pause_is_kept_while_the_worker_still_plays() {
        let mut clips = playing();
        assert!(clips.run(false) == set(1, true, false));
        clips.hear(1, PLAYS);
        assert!(clips.mute(true) == set(1, true, true));
    }

    #[test]
    fn a_late_report_does_not_take_back_play() {
        let mut clips = playing();
        clips.hear(1, ClipState::Paused { at_ms: 800 });
        clips.run(true);
        // The worker sent this before it heard about the decision.
        clips.hear(1, ClipState::Paused { at_ms: 900 });
        assert_eq!(now(&clips), Some((false, 900)));
        assert!(clips.mute(true) == set(1, false, true));
    }

    #[test]
    fn seeking_stays_within_the_clip() {
        let mut clips = Clips::default();
        assert!(clips.seek(5).is_none());
        clips.open(CHAT, ROW);
        assert!(clips.seek(5).is_none(), "the length isn't known yet");
        clips.hear_format(1, 10_000, false);
        for (to, to_ms) in [(0, 0), (4_000, 4_000), (u32::MAX, 10_000)] {
            assert!(clips.seek(to) == Some(Ask::SeekClip { play: 1, to_ms }));
            assert_eq!(now(&clips), Some((true, to_ms)), "before its frame");
        }
    }

    #[test]
    fn each_drawn_frame_is_acknowledged_once() {
        let mut clips = playing();
        assert!(clips.drawn().is_none(), "nothing arrived yet");
        let before = clips.frames;
        for frame in [4, 5] {
            assert!(clips.hear_frame(1, frame, 700, picture(64, 36)));
            assert!(clips.drawn() == Some(Ask::ClipShown { play: 1, frame }));
            assert!(clips.drawn().is_none());
        }
        assert_eq!(clips.frames, before + 2);
        // A position without a frame has nothing to draw.
        clips.hear(1, PLAYS);
        assert_eq!(clips.frames, before + 2);
    }

    #[test]
    fn the_end_releases_the_frame_and_the_decoder() {
        for (state, why) in [
            (ClipState::Ended, None),
            (
                ClipState::Failed(FileProblem::Read),
                Some(FileProblem::Read),
            ),
        ] {
            let mut clips = playing();
            clips.hear_frame(1, 1, 700, picture(64, 36));
            assert!(clips.hear(1, state));
            assert_eq!((now(&clips), clips.over), (None, Some(1)));
            assert_eq!(clips.failed(CHAT, ROW), why);
            assert_eq!(clips.draw(64, 36).size().width, 0);
            assert!(clips.close().is_none() && clips.drawn().is_none());
        }
    }

    #[test]
    fn a_damaged_frame_ends_the_clip() {
        let mut damaged = picture(64, 36);
        damaged.width += 1;
        let mut clips = playing();
        assert!(clips.hear_frame(1, 1, 700, damaged));
        assert_eq!((now(&clips), clips.over), (None, Some(1)));
        assert_eq!(clips.failed(CHAT, ROW), Some(FileProblem::Preview));
        assert_eq!(clips.failed(ChatId(4), ROW), None);
        assert_eq!(clips.failed(CHAT, RowId(8)), None);
        clips.forget(CHAT, RowId(8));
        assert!(clips.failed(CHAT, ROW).is_some());
        clips.open(CHAT, ROW);
        assert_eq!(clips.failed(CHAT, ROW), None, "another attempt");
    }

    #[test]
    fn a_clip_closes_with_its_conversation() {
        let mut clips = playing();
        assert!(clips.stay(Some(CHAT)).is_none());
        assert!(clips.stay(Some(ChatId(4))) == Some(Ask::CloseClip(1)));
        assert!(clips.stay(None).is_none(), "nothing is open");
        clips.open(CHAT, ROW);
        assert!(clips.stay(None) == Some(Ask::CloseClip(2)));
    }

    #[test]
    fn a_frame_keeps_its_shape_within_the_area() {
        for (frame, area, drawn) in [
            ((640, 360), (320, 180), (320, 180)),
            ((64, 48), (272, 160), (213, 160)),
            ((270, 480), (272, 480), (270, 480)),
            // The width alone would ask for 65,280 rows.
            ((2, 480), (272, 480), (2, 480)),
            ((640, 8), (640, 160), (640, 8)),
        ] {
            let mut clips = playing();
            clips.hear_frame(1, 1, 0, picture(frame.0, frame.1));
            let size = clips.draw(area.0, area.1).size();
            assert_eq!((size.width, size.height), drawn, "{frame:?}");
        }
    }

    #[test]
    fn times_are_short() {
        for (ms, text) in [
            (-1, "0:00"),
            (999, "0:00"),
            (61_000, "1:01"),
            (600_000, "10:00"),
            (3_599_999, "59:59"),
            (3_661_000, "1:01:01"),
        ] {
            assert_eq!(time(ms), text);
        }
    }
}
