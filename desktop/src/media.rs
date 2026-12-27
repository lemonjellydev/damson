//! Decoded pictures of the open conversation and the queue that requests them.
//!
//! The worker owns retained files and runs the isolated decoder. This module
//! holds pixels only, in memory, and drops them with the conversation. It
//! never sees the encoded file.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

use crate::link::{Ask, ChatId, FileProblem, Picture, PictureFrame, RowId};
use crate::picture::{MAX_HEIGHT, MAX_OUTPUT, MAX_WIDTH};

/// Pixel memory for one conversation. Holds two pictures of the largest
/// permitted size.
const BUDGET: usize = 2 * MAX_OUTPUT;

/// How long a row without pixels stays in the queue unless it asks again. The
/// list gives no notice when it drops a row that scrolled away.
const PATIENCE: Duration = Duration::from_millis(200);

pub struct Frame {
    pub image: Image,
    pub delay_ms: u32,
}

/// What a visible row can use.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Need {
    pub play: bool,
    /// Width on the screen in physical pixels.
    pub width: u32,
}

struct Waiting {
    row: RowId,
    need: Need,
    /// Not set for a row that already shows something. Its request follows a
    /// click or a change of size and is sent once.
    until: Option<Instant>,
}

/// Decoded pixels of one row. An animation that isn't playing keeps only its
/// first frame and is requested again to play.
pub struct Kept {
    row: RowId,
    /// The width these frames were made for.
    width: u32,
    pub frames: Vec<Frame>,
    pub moves: bool,
}

impl Kept {
    fn bytes(&self) -> usize {
        self.frames.iter().map(|f| size(&f.image)).sum()
    }
}

/// Progress of copying a retained file out of the encrypted store.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Export {
    Running,
    Saved(String),
    Failed(FileProblem),
}

#[derive(Default)]
pub struct Previews {
    chat: Option<ChatId>,
    /// The row that became visible last goes first.
    waiting: Vec<Waiting>,
    /// Outlives a change of conversation, because the worker still answers it.
    asked: Option<(ChatId, RowId, Need)>,
    /// Least recently shown first.
    kept: VecDeque<Kept>,
    /// Not requested again until the conversation is reopened.
    failed: HashMap<RowId, FileProblem>,
    /// A copy can finish after the conversation changed.
    exports: HashMap<(ChatId, RowId), Export>,
}

impl Previews {
    /// Release the pixels of another conversation.
    pub fn open(&mut self, chat: Option<ChatId>) {
        if self.chat != chat {
            self.chat = chat;
            self.waiting.clear();
            self.kept.clear();
            self.failed.clear();
        }
    }

    /// A row with a retained picture became visible or has other needs now.
    /// Returns whether frames were released.
    pub fn want(&mut self, chat: ChatId, row: RowId, need: Need, now: Instant) -> bool {
        if self.chat != Some(chat) || self.failed.contains_key(&row) {
            return false;
        }
        if let Some(asked) = &mut self.asked
            && (asked.0, asked.1) == (chat, row)
        {
            asked.2 = need;
            return false;
        }
        self.waiting.retain(|w| w.row != row);
        let mut until = Some(now + PATIENCE);
        let mut released = false;
        if let Some(at) = self.kept.iter().position(|k| k.row == row) {
            let mut kept = self.kept.remove(at);
            if let Some(kept) = kept.as_mut().filter(|k| !need.play && k.frames.len() > 1) {
                kept.frames.truncate(1);
                released = true;
            }
            let enough = |k: &Kept| {
                let plays = !k.moves || k.frames.len() > 1;
                k.width == need.width && (plays || !need.play)
            };
            let enough = kept.as_ref().is_some_and(enough);
            self.kept.extend(kept);
            until = None;
            if enough {
                return released;
            }
        }
        self.waiting.push(Waiting { row, need, until });
        released
    }

    /// The next request, one at a time.
    pub fn next(&mut self, now: Instant) -> Option<Ask> {
        let chat = self.chat.filter(|_| self.asked.is_none())?;
        self.waiting
            .retain(|w| w.until.is_none_or(|until| now < until));
        let Waiting { row, need, .. } = self.waiting.pop()?;
        self.asked = Some((chat, row, need));
        Some(Ask::Preview { chat, row })
    }

    /// Returns whether the open conversation has to be drawn again.
    pub fn hear(&mut self, chat: ChatId, row: RowId, result: Result<Picture, FileProblem>) -> bool {
        let answered = self.asked.take_if(|a| (a.0, a.1) == (chat, row));
        let Some((.., need)) = answered.filter(|_| self.chat == Some(chat)) else {
            return false;
        };
        // A concurrent export can occupy the reader. Keep cached pixels until a retry.
        if matches!(result, Err(FileProblem::Busy)) {
            return false;
        }
        self.kept.retain(|k| k.row != row);
        match result.and_then(|picture| kept(row, &picture, need).ok_or(FileProblem::Preview)) {
            Ok(kept) => {
                self.kept.push_back(kept);
                self.make_room();
            }
            Err(why) => {
                self.failed.insert(row, why);
            }
        }
        true
    }

    /// Stop the oldest animations before dropping a picture. The newest one
    /// always fits.
    fn make_room(&mut self) {
        let mut held: usize = self.kept.iter().map(Kept::bytes).sum();
        let older = self.kept.len().saturating_sub(1);
        for kept in self.kept.iter_mut().take(older) {
            if held <= BUDGET {
                return;
            }
            held -= kept.bytes();
            kept.frames.truncate(1);
            held += kept.bytes();
        }
        while held > BUDGET && self.kept.len() > 1 {
            held -= self.kept.pop_front().map_or(0, |k| k.bytes());
        }
    }

    pub fn shown(&self, row: RowId) -> Option<&Kept> {
        self.kept.iter().find(|k| k.row == row)
    }

    pub fn failed(&self, row: RowId) -> bool {
        self.failed.contains_key(&row)
    }

    /// Returns whether a copy may start. A running one has to finish first.
    pub fn export(&mut self, chat: ChatId, row: RowId) -> bool {
        let before = self.exports.insert((chat, row), Export::Running);
        before != Some(Export::Running)
    }

    pub fn exported(&mut self, chat: ChatId, row: RowId, result: Result<String, FileProblem>) {
        let state = result.map_or_else(Export::Failed, Export::Saved);
        self.exports.insert((chat, row), state);
    }

    pub fn exporting(&self, chat: ChatId, row: RowId) -> Option<&Export> {
        self.exports.get(&(chat, row))
    }
}

fn size(image: &Image) -> usize {
    let size = image.size();
    size.width as usize * size.height as usize * size_of::<Rgba8Pixel>()
}

/// Convert the decoder's output. The decoder handles untrusted files, so its
/// answer has to match the agreed limits.
fn kept(row: RowId, picture: &Picture, need: Need) -> Option<Kept> {
    let (width, height) = (picture.width, picture.height);
    if !(1..=MAX_WIDTH).contains(&width) || !(1..=MAX_HEIGHT).contains(&height) {
        return None;
    }
    let bytes = width as usize * height as usize * size_of::<Rgba8Pixel>();
    let count = picture.frames.len();
    let all = bytes.checked_mul(count)?;
    if !(1..=MAX_OUTPUT).contains(&all) || picture.frames.iter().any(|f| f.rgba.len() != bytes) {
        return None;
    }
    let from = (width as usize, height as usize);
    let frame = |f: &PictureFrame| Frame {
        image: scaled(&f.rgba, from, need.width as usize),
        delay_ms: f.delay_ms,
    };
    let shown = if need.play { count } else { 1 };
    Some(Kept {
        row,
        width: need.width,
        frames: picture.frames.iter().take(shown).map(frame).collect(),
        moves: count > 1,
    })
}

/// Pixels for a width on the screen. `rgba` has to hold exactly `from`.
pub fn scaled(rgba: &[u8], from: (usize, usize), width: usize) -> Image {
    let to = fit(from, width);
    if to == from {
        image(rgba, to)
    } else {
        image(&shrink(rgba, from, to), to)
    }
}

/// Blend neighboring source pixels for a larger width. The software renderer
/// repeats single pixels instead, which makes small text uneven. The colors
/// aren't weighted by alpha, so the picture has to be opaque.
pub fn enlarged(rgba: &[u8], from: (usize, usize), width: usize) -> Image {
    let to = (width, ((from.1 * width + from.0 / 2) / from.0).max(1));
    image(&enlarge(rgba, from, to), to)
}

/// The two source pixels around a target pixel and the share of the second in 1/256.
fn between(at: usize, from: usize, to: usize) -> (usize, usize, u16) {
    let center = ((2 * at + 1) * from * 128 / to).saturating_sub(128);
    let first = (center >> 8).min(from - 1);
    (first, (first + 1).min(from - 1), (center & 255) as u16)
}

fn blend(a: u8, b: u8, share: u16) -> u8 {
    ((u16::from(a) * (256 - share) + u16::from(b) * share) >> 8) as u8
}

fn enlarge(rgba: &[u8], from: (usize, usize), to: (usize, usize)) -> Vec<u8> {
    let columns: Vec<_> = (0..to.0).map(|x| between(x, from.0, to.0)).collect();
    let stretch = |row: usize| -> Vec<u8> {
        let row = rgba[row * from.0 * 4..][..from.0 * 4].as_chunks::<4>().0;
        let pixel = |&(a, b, share): &(usize, usize, u16)| {
            [0, 1, 2, 3].map(|c| blend(row[a][c], row[b][c], share))
        };
        columns.iter().flat_map(pixel).collect()
    };
    // Each source row is stretched once and used for several target rows.
    let (mut above, mut below) = ((0, stretch(0)), (0, stretch(0)));
    let mut out = Vec::with_capacity(to.0 * to.1 * 4);
    for y in 0..to.1 {
        let (first, second, share) = between(y, from.1, to.1);
        if below.0 == first {
            std::mem::swap(&mut above, &mut below);
        }
        for (held, row) in [(&mut above, first), (&mut below, second)] {
            if held.0 != row {
                *held = (row, stretch(row));
            }
        }
        out.extend(
            above
                .1
                .iter()
                .zip(&below.1)
                .map(|(a, b)| blend(*a, *b, share)),
        );
    }
    out
}

fn image(rgba: &[u8], (width, height): (usize, usize)) -> Image {
    let pixels = SharedPixelBuffer::clone_from_slice(rgba, width as u32, height as u32);
    Image::from_rgba8(pixels)
}

/// Reduce to the width on the screen. Never enlarge.
fn fit((width, height): (usize, usize), wanted: usize) -> (usize, usize) {
    if !(1..width).contains(&wanted) {
        return (width, height);
    }
    let high = (height * wanted + width / 2) / width;
    (wanted, high.max(1))
}

/// Which target pixels one source pixel falls on, and how much of it. Both
/// scales are multiplied out, so a target pixel receives `from` in total.
fn shares(at: usize, from: usize, to: usize) -> [(usize, f32); 2] {
    let (start, end) = (at * to, (at + 1) * to);
    let first = start / from;
    let border = (first + 1) * from;
    let rest = end.saturating_sub(border);
    [(first, (to - rest) as f32), (first + 1, rest as f32)]
}

/// Average all source pixels covered by each output pixel. Weight colors by
/// alpha so transparent pixels do not tint the visible part of the image.
fn shrink(rgba: &[u8], from: (usize, usize), to: (usize, usize)) -> Vec<u8> {
    let columns: Vec<_> = (0..from.0).map(|x| shares(x, from.0, to.0)).collect();
    // The spare column and row receive nothing.
    let mut sums = vec![[0.0_f32; 4]; to.0 + 1];
    let mut next = sums.clone();
    let mut line = sums.clone();
    let area = (from.0 * from.1) as f32;
    let mut out = Vec::with_capacity(to.0 * to.1 * 4);
    for (y, row) in rgba.chunks_exact(from.0 * 4).enumerate() {
        line.fill([0.0; 4]);
        for (pixel, column) in row.as_chunks::<4>().0.iter().zip(&columns) {
            let alpha = f32::from(pixel[3]);
            let color = [0, 1, 2].map(|c| f32::from(pixel[c]) * alpha);
            for (x, weight) in column {
                for c in 0..3 {
                    line[*x][c] += color[c] * weight;
                }
                line[*x][3] += alpha * weight;
            }
        }
        let [(at, here), (_, below)] = shares(y, from.1, to.1);
        for ((sum, next), value) in sums.iter_mut().zip(&mut next).zip(&line) {
            for c in 0..4 {
                sum[c] += value[c] * here;
                next[c] += value[c] * below;
            }
        }
        // The last source row of this target row.
        if (y + 1) * to.1 >= (at + 1) * from.1 {
            for sum in &sums[..to.0] {
                let alpha = sum[3].max(f32::MIN_POSITIVE);
                out.extend([0, 1, 2].map(|c| (sum[c] / alpha).round() as u8));
                out.push((sum[3] / area).round() as u8);
            }
            std::mem::swap(&mut sums, &mut next);
            next.fill([0.0; 4]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::LazyLock;

    static NOW: LazyLock<Instant> = LazyLock::new(Instant::now);

    const CHAT: ChatId = ChatId(1);
    const OTHER: ChatId = ChatId(2);
    const PLAY: Need = need(true);
    const REST: Need = need(false);
    const FULL: usize = (MAX_WIDTH * MAX_HEIGHT * 4) as usize;

    const fn need(play: bool) -> Need {
        Need {
            play,
            width: MAX_WIDTH,
        }
    }

    fn picture(width: u32, height: u32, frames: usize) -> Picture {
        let frame = || PictureFrame {
            rgba: vec![7; (width * height * 4) as usize],
            delay_ms: 100,
        };
        Picture {
            width,
            height,
            frames: (0..frames).map(|_| frame()).collect(),
        }
    }

    fn opened() -> Previews {
        let mut previews = Previews::default();
        previews.open(Some(CHAT));
        previews
    }

    fn want(previews: &mut Previews, row: u64) {
        previews.want(CHAT, RowId(row), PLAY, *NOW);
    }

    fn asked(previews: &mut Previews) -> Option<u64> {
        previews.next(*NOW).map(|ask| match ask {
            Ask::Preview { row, .. } => row.0,
            _ => panic!("not a preview"),
        })
    }

    fn frames(previews: &Previews, row: u64) -> usize {
        previews.shown(RowId(row)).map_or(0, |k| k.frames.len())
    }

    /// Request a row and answer with the picture.
    fn show(previews: &mut Previews, row: u64, need: Need, picture: Picture) {
        previews.want(CHAT, RowId(row), need, *NOW);
        assert_eq!(asked(previews), Some(row));
        assert!(previews.hear(CHAT, RowId(row), Ok(picture)));
    }

    #[test]
    fn one_picture_at_a_time_and_the_newest_row_first() {
        let mut previews = opened();
        for row in [1, 2, 3, 2] {
            want(&mut previews, row);
        }
        assert_eq!(asked(&mut previews), Some(2));
        assert_eq!(asked(&mut previews), None, "one at a time");
        want(&mut previews, 2);
        assert!(previews.hear(CHAT, RowId(2), Ok(picture(4, 2, 1))));
        assert_eq!(asked(&mut previews), Some(3));
        assert!(previews.hear(CHAT, RowId(3), Err(FileProblem::Preview)));
        assert!(previews.failed(RowId(3)) && !previews.failed(RowId(2)));
        want(&mut previews, 2);
        want(&mut previews, 3);
        assert_eq!(asked(&mut previews), Some(1), "no repeat after an answer");
        assert_eq!(frames(&previews, 2), 1);
    }

    #[test]
    fn a_busy_worker_is_not_an_unreadable_picture() {
        let mut previews = opened();
        want(&mut previews, 1);
        assert_eq!(asked(&mut previews), Some(1));
        assert!(!previews.hear(CHAT, RowId(1), Err(FileProblem::Busy)));
        assert!(!previews.failed(RowId(1)));
        // Retry on a new visibility event to avoid a busy loop.
        assert_eq!(asked(&mut previews), None);
        want(&mut previews, 1);
        assert_eq!(asked(&mut previews), Some(1));
        previews.hear(CHAT, RowId(1), Ok(picture(1, 1, 3)));
        assert!(previews.shown(RowId(1)).is_some());
        // Pixels on screen stay when a request for a larger copy is refused.
        previews.want(CHAT, RowId(1), REST, *NOW);
        previews.want(CHAT, RowId(1), PLAY, *NOW);
        if asked(&mut previews).is_some() {
            previews.hear(CHAT, RowId(1), Err(FileProblem::Busy));
        }
        assert!(previews.shown(RowId(1)).is_some());
    }

    #[test]
    fn rows_that_scrolled_away_are_forgotten() {
        let mut previews = opened();
        for row in 0..500 {
            want(&mut previews, row);
        }
        assert_eq!(asked(&mut previews), Some(499));
        // Many small pictures can be visible at once. Only these ask again.
        let later = *NOW + PATIENCE;
        for row in 10..60 {
            previews.want(CHAT, RowId(row), PLAY, later);
        }
        previews.hear(CHAT, RowId(499), Err(FileProblem::Preview));
        let mut seen = Vec::new();
        while let Some(Ask::Preview { row, .. }) = previews.next(later) {
            seen.push(row.0);
            previews.hear(CHAT, row, Ok(picture(1, 1, 3)));
        }
        assert_eq!(seen, (10..60).rev().collect::<Vec<_>>());
        // A click on a visible picture is not repeated and never expires.
        previews.want(CHAT, RowId(10), REST, later);
        previews.want(CHAT, RowId(10), PLAY, later);
        assert!(previews.next(later + 100 * PATIENCE).is_some());
    }

    #[test]
    fn another_conversation_gets_no_pixels_and_no_second_request() {
        let mut previews = opened();
        want(&mut previews, 1);
        want(&mut previews, 2);
        assert_eq!(asked(&mut previews), Some(2));
        previews.open(Some(OTHER));
        want(&mut previews, 3);
        previews.want(OTHER, RowId(2), PLAY, *NOW);
        assert_eq!(asked(&mut previews), None, "the first one still runs");
        assert!(
            !previews.hear(OTHER, RowId(2), Ok(picture(1, 1, 1))),
            "not asked"
        );
        assert!(!previews.hear(CHAT, RowId(2), Ok(picture(1, 1, 1))));
        assert_eq!(frames(&previews, 2), 0);
        assert_eq!(asked(&mut previews), Some(2), "now its own row");
        assert!(previews.hear(OTHER, RowId(2), Ok(picture(1, 1, 1))));
        assert_eq!(frames(&previews, 2), 1);
        previews.open(None);
        assert_eq!(frames(&previews, 2), 0);
    }

    #[test]
    fn output_outside_the_limits_is_never_shown() {
        let mut short = picture(4, 4, 2);
        short.frames[1].rgba.pop();
        let mut long = picture(4, 4, 1);
        long.frames[0].rgba.push(0);
        let huge = Picture {
            width: u32::MAX,
            height: u32::MAX,
            frames: picture(1, 1, 1).frames,
        };
        for wrong in [
            picture(4, 4, 0),
            picture(0, 4, 1),
            picture(MAX_WIDTH + 1, 1, 1),
            picture(1, MAX_HEIGHT + 1, 1),
            short,
            long,
            huge,
            picture(MAX_WIDTH, MAX_HEIGHT, MAX_OUTPUT / FULL + 1),
        ] {
            let mut previews = opened();
            show(&mut previews, 1, PLAY, wrong);
            assert!(previews.failed(RowId(1)));
            assert_eq!(frames(&previews, 1), 0);
        }
    }

    #[test]
    fn a_stopped_animation_keeps_one_frame_and_plays_after_a_new_request() {
        let mut previews = opened();
        show(&mut previews, 1, REST, picture(2, 2, 5));
        assert_eq!(frames(&previews, 1), 1);
        assert!(previews.shown(RowId(1)).unwrap().moves);
        previews.want(CHAT, RowId(1), REST, *NOW);
        assert_eq!(asked(&mut previews), None, "nothing is missing");
        show(&mut previews, 1, PLAY, picture(2, 2, 5));
        assert_eq!(frames(&previews, 1), 5);
        want(&mut previews, 1);
        assert_eq!(asked(&mut previews), None, "complete");
        assert!(previews.want(CHAT, RowId(1), REST, *NOW));
        assert_eq!(frames(&previews, 1), 1);
        assert!(!previews.want(CHAT, RowId(1), REST, *NOW));
        // A click while the request runs decides what is kept.
        want(&mut previews, 2);
        assert_eq!(asked(&mut previews), Some(2));
        previews.want(CHAT, RowId(2), REST, *NOW);
        previews.hear(CHAT, RowId(2), Ok(picture(2, 2, 5)));
        assert_eq!(frames(&previews, 2), 1);
        // A still picture is complete either way.
        show(&mut previews, 3, REST, picture(2, 2, 1));
        want(&mut previews, 3);
        assert_eq!(asked(&mut previews), None);
    }

    #[test]
    fn a_picture_is_reduced_to_the_screen_and_requested_again_for_another_size() {
        let mut previews = opened();
        let need = |width| Need { play: true, width };
        let width = |p: &Previews| p.shown(RowId(1)).unwrap().frames[0].image.size().width;
        show(&mut previews, 1, need(20), picture(40, 30, 1));
        let size = previews.shown(RowId(1)).unwrap().frames[0].image.size();
        assert_eq!((size.width, size.height), (20, 15));
        previews.want(CHAT, RowId(1), need(20), *NOW);
        assert_eq!(asked(&mut previews), None, "nothing changed");
        previews.want(CHAT, RowId(1), need(80), *NOW);
        assert_eq!(asked(&mut previews), Some(1));
        assert_eq!(width(&previews), 20, "shown until the answer");
        previews.hear(CHAT, RowId(1), Ok(picture(40, 30, 1)));
        assert_eq!(width(&previews), 40, "never enlarged");
        previews.want(CHAT, RowId(1), need(80), *NOW);
        assert_eq!(asked(&mut previews), None);
        assert_eq!(fit((640, 1), 320), (320, 1));
        assert_eq!(fit((640, 480), 0), (640, 480));
    }

    #[test]
    fn reducing_averages_every_pixel_and_ignores_hidden_colors() {
        const RED: [u8; 4] = [255, 0, 0, 255];
        const CLEAR: [u8; 4] = [0, 255, 0, 0];
        let gray = |v: u8| [v, v, v, 255];
        let shrink = |pixels: &[[u8; 4]], from, to| shrink(&pixels.concat(), from, to);
        // Taking every second pixel would show only one of the two colors.
        let checks = [gray(0), gray(200), gray(200), gray(0)];
        assert_eq!(shrink(&checks, (2, 2), (1, 1)), gray(100));
        let stripes = [gray(0), gray(90), gray(180)];
        assert_eq!(
            shrink(&stripes, (3, 1), (2, 1)),
            [gray(30), gray(150)].concat()
        );
        assert_eq!(
            shrink(&stripes, (1, 3), (1, 2)),
            [gray(30), gray(150)].concat()
        );
        assert_eq!(shrink(&[RED, CLEAR], (2, 1), (1, 1)), [255, 0, 0, 128]);
        assert_eq!(shrink(&[CLEAR; 2], (2, 1), (1, 1)), [0; 4]);
        for (from, to) in [
            ((640, 480), (320, 240)),
            ((7, 5), (3, 2)),
            ((97, 61), (96, 60)),
        ] {
            let plain = vec![[13, 77, 201, 255]; from.0 * from.1];
            let small = vec![[13, 77, 201, 255]; to.0 * to.1];
            assert!(
                shrink(&plain, from, to) == small.concat(),
                "{from:?} to {to:?}"
            );
        }
    }

    #[test]
    fn memory_stays_bounded_and_animations_stop_first() {
        // Two of these and one stopped animation fit.
        let most = MAX_OUTPUT / FULL - 1;
        let large = || picture(MAX_WIDTH, MAX_HEIGHT, most);
        let still = || picture(MAX_WIDTH, MAX_HEIGHT, 1);
        let held = |p: &Previews| p.kept.iter().map(Kept::bytes).sum::<usize>();
        let mut previews = opened();
        show(&mut previews, 1, PLAY, large());
        show(&mut previews, 2, PLAY, large());
        // Scrolling back to the first one makes the second the oldest.
        want(&mut previews, 1);
        show(&mut previews, 3, PLAY, large());
        let left = [1, 2, 3].map(|row| frames(&previews, row));
        assert_eq!(left, [most, 1, most]);
        assert!(held(&previews) <= BUDGET);
        let many = (BUDGET / FULL) as u64 + 10;
        for row in 10..10 + many {
            show(&mut previews, row, PLAY, still());
            assert!(held(&previews) <= BUDGET);
        }
        assert_eq!([1, 2, 3, 10].map(|row| frames(&previews, row)), [0; 4]);
        assert_eq!(frames(&previews, 9 + many), 1);
        show(&mut previews, 2, PLAY, large());
        assert_eq!(frames(&previews, 2), most, "asked for again when needed");
    }

    #[test]
    fn a_copy_runs_once_at_a_time_and_ends_in_its_own_conversation() {
        let mut previews = opened();
        assert!(previews.export(CHAT, RowId(1)));
        assert!(!previews.export(CHAT, RowId(1)), "still running");
        assert!(previews.export(OTHER, RowId(1)));
        previews.open(Some(OTHER));
        previews.exported(CHAT, RowId(1), Ok("cat (2).png".into()));
        previews.open(Some(CHAT));
        let saved = Export::Saved("cat (2).png".into());
        assert_eq!(previews.exporting(CHAT, RowId(1)), Some(&saved));
        let running = Some(&Export::Running);
        assert_eq!(previews.exporting(OTHER, RowId(1)), running);
        assert!(previews.export(CHAT, RowId(1)), "a second copy is fine");
        previews.exported(CHAT, RowId(1), Err(FileProblem::Full));
        let failed = Export::Failed(FileProblem::Full);
        assert_eq!(previews.exporting(CHAT, RowId(1)), Some(&failed));
    }

    #[test]
    fn enlarging_blends_neighbors_and_keeps_the_edges() {
        let gray =
            |values: &[u8]| -> Vec<u8> { values.iter().flat_map(|v| [*v, *v, *v, 255]).collect() };
        let values = |rgba: &[u8]| -> Vec<u8> {
            let pixels = rgba.as_chunks::<4>().0;
            assert!(pixels.iter().all(|p| p[0] == p[1] && p[3] == 255));
            pixels.iter().map(|p| p[0]).collect()
        };
        // Pixel centers stay in place, so the outer ones aren't blended.
        assert_eq!(
            values(&enlarge(&gray(&[0, 128]), (2, 1), (4, 1))),
            [0, 32, 96, 128]
        );
        assert_eq!(
            values(&enlarge(&gray(&[0, 128]), (1, 2), (1, 4))),
            [0, 32, 96, 128]
        );
        // Rows are reused, and the result doesn't depend on that.
        let source: Vec<u8> = (0..35).map(|i| (i * 37 % 251) as u8).collect();
        let turned: Vec<u8> = (0..35).map(|i| source[i % 7 * 5 + i / 7]).collect();
        let wide = values(&enlarge(&gray(&source), (5, 7), (13, 19)));
        let high = values(&enlarge(&gray(&turned), (7, 5), (19, 13)));
        for (at, value) in wide.iter().enumerate() {
            assert!(value.abs_diff(high[at % 13 * 19 + at / 13]) <= 1);
        }
        // A picture of one color keeps it everywhere.
        for (from, to) in [((1, 1), (9, 9)), ((640, 1), (641, 1)), ((3, 200), (4, 267))] {
            let same = enlarge(&gray(&vec![90; from.0 * from.1]), from, to);
            assert_eq!(same.len(), to.0 * to.1 * 4);
            assert!(values(&same).iter().all(|v| *v == 90));
        }
    }
}
