//! Shows the screen that a friend shares in the current call.
//!
//! The worker owns capture, transport and decoding. It sends the next picture
//! only after the current one is acknowledged, and this module acknowledges a
//! picture when a window has drawn it. A covered window or another open chat
//! therefore pauses the pictures instead of queueing them. Pixels stay in
//! memory and are released when the call, the offer or the watching ends.

use crate::app::App;
use crate::link::{Ask, CallId, Picture};
use crate::windows::Which;
use crate::{Call, choose, media, view};
use slint::{Global, Image};

/// Whether capture can include system audio. The Windows capture rejects a
/// request for it, so the menu must not offer it there.
pub const SYSTEM_AUDIO: bool = cfg!(target_os = "macos");

/// Where a watched screen appears.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum View {
    /// In the panel of the call.
    #[default]
    Inline,
    /// In a window of its own.
    Apart,
    /// Covers the display. Leaving it restores the view it came from.
    Full { apart: bool },
}

impl View {
    /// Asking for the full screen again leaves it.
    fn turn(self, to: &str) -> Self {
        match (to, self) {
            ("apart", _) | ("full", Self::Full { apart: true }) => Self::Apart,
            ("full", Self::Inline) => Self::Full { apart: false },
            ("full", Self::Apart) => Self::Full { apart: true },
            _ => Self::Inline,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Apart => "apart",
            Self::Full { .. } => "full",
        }
    }
}

/// The newest picture of a stream. The worker sends the next one after a window
/// has drawn it.
#[derive(Default)]
pub struct Canvas {
    size: (usize, usize),
    rgba: Vec<u8>,
    /// Number of a picture that no window has drawn yet.
    waiting: Option<u64>,
}

impl Canvas {
    /// Returns whether the picture can be drawn. The pixels come from a decoder
    /// that handles data of the friend.
    pub fn hear(&mut self, frame: u64, picture: Picture) -> bool {
        let (width, height) = (picture.width as usize, picture.height as usize);
        let bytes = width.checked_mul(height).and_then(|n| n.checked_mul(4));
        let mut frames = picture.frames.into_iter();
        let (Some(only), None) = (frames.next(), frames.next()) else {
            return false;
        };
        if only.rgba.is_empty() || bytes != Some(only.rgba.len()) {
            return false;
        }
        (self.size, self.rgba) = ((width, height), only.rgba);
        self.waiting = Some(frame);
        true
    }

    /// The picture for a width in physical pixels.
    pub fn draw(&self, width: usize) -> Image {
        if self.rgba.is_empty() {
            return Image::default();
        }
        if width > self.size.0 {
            media::enlarged(&self.rgba, self.size, width)
        } else {
            media::scaled(&self.rgba, self.size, width)
        }
    }

    /// The number to acknowledge, once for each picture that was drawn.
    pub fn drawn(&mut self) -> Option<u64> {
        self.waiting.take()
    }

    /// Width for a height of 1, or zero before the first picture.
    pub fn shape(&self) -> f32 {
        let (width, height) = self.size;
        width as f32 / height.max(1) as f32
    }
}

/// The watched screen.
#[derive(Default)]
pub struct Screen {
    /// Call and offer that the user watches.
    of: Option<(CallId, u32)>,
    canvas: Canvas,
}

impl Screen {
    /// Release the pixels of another offer. Returns whether the offer changed.
    pub fn follow(&mut self, of: Option<(CallId, u32)>) -> bool {
        let news = self.of != of;
        if news {
            *self = Self {
                of,
                ..Self::default()
            };
        }
        news
    }

    /// Returns whether the picture can be drawn, or `None` if nobody watches
    /// that offer anymore.
    pub fn hear(&mut self, of: (CallId, u32), frame: u64, picture: Picture) -> Option<bool> {
        self.of.filter(|now| *now == of)?;
        Some(self.canvas.hear(frame, picture))
    }

    /// The picture for a width in physical pixels.
    pub fn draw(&self, width: usize) -> Image {
        self.canvas.draw(width)
    }

    /// Request the next picture, once for each one that was drawn.
    pub fn drawn(&mut self) -> Option<Ask> {
        let ((call, share), frame) = (self.of?, self.canvas.drawn()?);
        Some(Ask::ScreenShown { call, share, frame })
    }

    /// Width for a height of 1, or zero before the first picture.
    pub fn shape(&self) -> f32 {
        self.canvas.shape()
    }
}

impl App {
    pub fn phones(&self) -> [Call<'_>; 3] {
        [
            Call::get(&self.main),
            Call::get(&self.chat),
            Call::get(&self.screen_window),
        ]
    }

    /// Open the system picker. It belongs to the window with the button.
    pub fn share_screen(&mut self, id: &str, audio: bool) {
        let owner = choose::owner(self.window(self.chat_window()));
        let calls = &mut self.talks.calls;
        let call = calls.now.filter(|c| view::call_id(c.id) == id);
        let ask = call.and_then(|c| calls.share(c.id, owner, audio));
        self.ask(ask);
    }

    /// Start to watch the offered screen, or show a watched one elsewhere.
    pub fn watch_screen(&mut self, id: &str, to: &str) {
        let calls = &mut self.talks.calls;
        let Some(call) = calls.now.filter(|c| view::call_id(c.id) == id) else {
            return;
        };
        let ask = calls.watch(call.id, true);
        if ask.is_some() || call.watched().is_some() {
            self.view = self.view.turn(to);
        }
        self.ask(ask);
        self.show_call();
    }

    pub fn leave_full_screen(&mut self) {
        if matches!(self.view, View::Full { .. }) {
            self.view = self.view.turn("full");
            self.show_call();
        }
    }

    pub fn stop_watching(&mut self) {
        if let Some(call) = self.talks.calls.live().copied() {
            let ask = self.talks.calls.watch(call.id, false);
            self.ask(ask);
            self.show_call();
        }
    }

    /// Adapt the views and the additional window to the state of the call.
    pub fn show_screen(&mut self) {
        let call = self.talks.calls.live();
        let of = call.and_then(|c| Some((c.id, c.watched()?)));
        if self.talks.screen.borrow_mut().follow(of) {
            self.show_picture();
        }
        let view = of.map(|_| self.view);
        for call in self.phones() {
            call.set_view(view.map_or("", View::name).into());
        }
        self.place_screen(view.unwrap_or_default());
    }

    /// Draw the newest picture, except in a window that nobody can see.
    pub fn show_picture(&mut self) {
        self.pictured = self.pictured.wrapping_add(1);
        let shape = self.talks.screen.borrow().shape();
        for (call, away) in self.phones().iter().zip(self.away) {
            if !away || shape == 0.0 {
                call.set_shape(shape);
                call.set_picture_number(self.pictured);
            }
        }
    }

    /// Damaged pixels end the watching, because nothing would request the next picture.
    pub fn refuse_picture(&mut self) {
        if let Some(call) = self.talks.calls.live().copied() {
            let ask = self.talks.calls.refuse(call.id);
            self.ask(ask);
            self.show_call();
        }
    }

    pub fn picture_drawn(&mut self) {
        let ask = self.talks.screen.borrow_mut().drawn();
        self.ask(ask);
    }

    /// Pause animations and pictures in a window that nobody can see.
    pub fn set_away(&mut self, which: Which, away: bool) {
        self.away[which as usize] = away;
        let [main, chat] = self.talks();
        match which {
            Which::Main => main.set_away(away),
            Which::Chat => chat.set_away(away),
            Which::Screen => {}
        }
        if !away {
            self.show_picture();
            self.show_clip();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::PictureFrame;

    const CALL: CallId = CallId::Theirs(1);
    const OF: (CallId, u32) = (CALL, 4);

    fn picture(width: u32, height: u32) -> Picture {
        let rgba = vec![90; (width * height * 4) as usize];
        let frames = vec![PictureFrame { delay_ms: 0, rgba }];
        Picture {
            width,
            height,
            frames,
        }
    }

    fn shown(frame: u64) -> Option<Ask> {
        Some(Ask::ScreenShown {
            call: CALL,
            share: 4,
            frame,
        })
    }

    fn watched() -> Screen {
        let mut screen = Screen::default();
        assert!(screen.follow(Some(OF)));
        screen
    }

    #[test]
    fn each_drawn_picture_is_acknowledged_once() {
        let mut screen = watched();
        assert!(screen.drawn().is_none(), "nothing arrived yet");
        assert_eq!(screen.hear(OF, 1, picture(64, 36)), Some(true));
        assert!(screen.drawn() == shown(1));
        // Another width draws the same picture again.
        assert!(screen.drawn().is_none());
        assert_eq!(screen.hear(OF, 2, picture(64, 36)), Some(true));
        assert!(screen.drawn() == shown(2));
    }

    #[test]
    fn only_the_watched_offer_is_shown() {
        let mut screen = Screen::default();
        assert_eq!(screen.hear(OF, 1, picture(64, 36)), None);
        let mut screen = watched();
        for other in [(CALL, 5), (CallId::Theirs(2), 4)] {
            assert_eq!(screen.hear(other, 1, picture(64, 36)), None);
        }
        assert!((screen.shape(), screen.drawn()) == (0.0, None));
    }

    #[test]
    fn another_offer_or_none_releases_the_picture() {
        for next in [None, Some((CALL, 5)), Some((CallId::Theirs(2), 4))] {
            let mut screen = watched();
            screen.hear(OF, 1, picture(64, 36));
            assert!(!screen.follow(Some(OF)), "still the same");
            assert!(screen.shape() > 1.7);
            assert!(screen.follow(next));
            assert!((screen.shape(), screen.drawn()) == (0.0, None));
            assert_eq!(screen.draw(64).size().width, 0);
            assert!(screen.canvas.rgba.capacity() == 0, "the pixels are gone");
        }
    }

    #[test]
    fn a_picture_needs_the_pixels_it_claims() {
        let changed = |change: fn(&mut Picture)| {
            let mut picture = picture(64, 36);
            change(&mut picture);
            picture
        };
        let second = |p: &mut Picture| {
            let rgba = p.frames[0].rgba.clone();
            p.frames.push(PictureFrame { delay_ms: 0, rgba });
        };
        let wrong = [
            changed(|p| p.width += 1),
            changed(|p| p.height = 0),
            changed(|p| (p.width, p.height) = (u32::MAX, u32::MAX)),
            changed(|p| p.frames.clear()),
            changed(|p| p.frames[0].rgba.truncate(5)),
            changed(|p| (p.width, p.frames[0].rgba) = (0, Vec::new())),
            changed(second),
        ];
        for picture in wrong {
            let mut screen = watched();
            screen.hear(OF, 1, self::picture(64, 36));
            assert!(screen.drawn() == shown(1));
            assert_eq!(screen.hear(OF, 2, picture), Some(false));
            assert!(screen.drawn().is_none());
        }
    }

    #[test]
    fn a_picture_fits_the_width_on_the_screen() {
        let mut screen = watched();
        // Larger than a picture in a message can be.
        screen.hear(OF, 1, picture(1920, 1080));
        for (width, size) in [(480, (480, 270)), (2560, (2560, 1440)), (0, (1920, 1080))] {
            let drawn = screen.draw(width).size();
            assert_eq!((drawn.width, drawn.height), size);
        }
    }

    #[test]
    fn any_shape_fits_the_tile_in_a_low_window() {
        use crate::scrolling::Offscreen;
        use crate::{Art, CallItem, MainWindow, Options, Start, Talk};
        use slint::platform::{WindowEvent, update_timers_and_animations};
        use slint::{ComponentHandle, LogicalSize, ModelRc, VecModel};
        use std::cell::RefCell;
        use std::rc::Rc;

        // Picture area of the tile in logical pixels.
        const TILE: (f32, f32) = (52.0, 32.0);

        slint::platform::set_platform(Box::new(Offscreen)).unwrap();
        // The width of the chat list and the scale decide where the tile starts.
        // A thin picture only covers a pixel in some positions.
        let views = [1.0, 1.5, 1.75, 2.5].map(|scale| [(scale, 900.0), (scale, 340.0)]);
        for (scale_factor, width) in views.into_iter().flatten() {
            for from in [(480, 270), (270, 480), (640, 1), (1, 480)] {
                let mut screen = watched();
                assert_eq!(screen.hear(OF, 1, picture(from.0, from.1)), Some(true));
                let shape = screen.shape();
                let main = MainWindow::new().unwrap();
                main.set_layout(1);
                Options::get(&main).set_layout(1);
                Start::get(&main).set_open(false);
                let window = main.window();
                window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
                window.set_size(LogicalSize::new(width, 300.0));
                Art::get(&main).set_scale(scale_factor);
                let talk = Talk::get(&main);
                talk.set_id("c1".into());
                talk.set_page("talk".into());
                talk.set_joined(true);

                let call = Call::get(&main);
                call.set_now(ModelRc::new(VecModel::from(vec![CallItem {
                    chat: "c1".into(),
                    stage: "on".into(),
                    offer: "watching".into(),
                    ..CallItem::default()
                }])));
                call.set_view("inline".into());
                call.set_shape(shape);
                let drawn = Rc::new(RefCell::new(Vec::new()));
                let sizes = Rc::clone(&drawn);
                call.on_picture(move |_, width| {
                    let image = screen.draw(usize::try_from(width).unwrap());
                    sizes.borrow_mut().push((width, image.size().height));
                    image
                });
                main.show().unwrap();
                update_timers_and_animations();
                // The renderer panics if an image has more than 32,767 rows.
                window.take_snapshot().unwrap();
                main.hide().unwrap();

                let wide = (TILE.0.min(TILE.1 * shape) * scale_factor).round() as i32;
                let rows = from.1.max((TILE.1 * scale_factor).ceil() as u32);
                let drawn = drawn.borrow();
                assert!(!drawn.is_empty(), "the tile shows the picture");
                assert!(
                    drawn.iter().all(|&(w, high)| w == wide && high <= rows),
                    "{from:?} at {scale_factor}: {drawn:?}"
                );
            }
        }
    }

    #[test]
    fn full_screen_returns_to_the_view_it_came_from() {
        for view in [View::Inline, View::Apart] {
            let full = view.turn("full");
            assert_eq!(full.name(), "full");
            assert_eq!(full.turn("full"), view);
            assert_eq!(full.turn("inline"), View::Inline);
        }
        assert_eq!(View::Inline.turn("apart"), View::Apart);
        assert_eq!(View::Apart.turn("inline"), View::Inline);
    }
}
