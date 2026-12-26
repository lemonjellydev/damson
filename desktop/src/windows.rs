//! The window on the screen: the chat splits off into its own window, follows the pointer, snaps
//! back beside the list and joins again.

use crate::app::{App, later, soon, with_app};
use crate::dock::{self, Rect, Side};
use crate::link::Layout;
use crate::{Art, Question};
use slint::winit_030::{CustomApplicationHandler, EventResult, WinitWindowAccessor, winit};
use slint::{ComponentHandle, Global, PhysicalPosition, PhysicalSize};
use std::time::Duration;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::window::Window as RealWindow;

/// The narrowest chat window, at 100% scaling. The same as in `windows.slint`.
const MIN_CHAT: f32 = 280.0;
/// The list's other side when it stands alone, at 100% scaling.
const ALONE_HIGH: f32 = 600.0;
const ALONE_WIDE: f32 = 640.0;
/// Between the list and a split chat after the layout changed, at 100% scaling. More than the
/// distance at which they snap.
const GAP: f32 = 24.0;
/// How long the split chat stays up after joining, so the window below can draw it first.
const HANDOVER: Duration = Duration::from_millis(60);
/// How long a window needs to come back from filling the screen.
const RESTORE: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Which {
    Main,
    Chat,
}

/// Where the chat is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Place {
    Inside,
    Outside,
    Closed,
}

#[derive(Clone, Copy)]
pub enum Drag {
    /// Pressed on the chat's top line inside the window, but not pulled far enough yet.
    Pull { from: (i32, i32) },
    Move {
        which: Which,
        from: (i32, i32),
        start: Rect,
    },
}

pub fn rect(window: &slint::Window) -> Rect {
    let (at, size) = (window.position(), window.size());
    Rect {
        x: at.x,
        y: at.y,
        w: size.width as i32,
        h: size.height as i32,
    }
}

pub fn place(window: &slint::Window, to: Rect) {
    let now = rect(window);
    if (now.w, now.h) != (to.w, to.h) {
        window.set_size(PhysicalSize::new(to.w.max(1) as u32, to.h.max(1) as u32));
    }
    if (now.x, now.y) != (to.x, to.y) {
        window.set_position(PhysicalPosition::new(to.x, to.y));
    }
}

impl App {
    pub fn window(&self, which: Which) -> &slint::Window {
        match which {
            Which::Main => self.main.window(),
            Which::Chat => self.chat.window(),
        }
    }

    pub fn side(&self) -> Side {
        match self.talks.look.now.layout {
            Layout::Shelf => Side::Below,
            Layout::List => Side::Right,
        }
    }

    /// The list's part of the joined window in screen pixels.
    fn keep(&self) -> i32 {
        (self.main.get_keep() * self.main.window().scale_factor()).round() as i32
    }

    /// The list as it stands in the joined window, whatever size it has now.
    fn list_part(&self) -> Rect {
        let now = rect(self.main.window());
        match self.side() {
            Side::Right => Rect {
                w: self.keep(),
                ..now
            },
            Side::Below => Rect {
                h: self.keep(),
                ..now
            },
        }
    }

    /// The strip for a call came or went. A shelf that stands alone has no room for it, so it grows
    /// upward, away from the chat below it.
    pub fn make_room(&self, more: f32) {
        let window = self.main.window();
        if more == 0.0 || self.place == Place::Inside || self.side() != Side::Below {
            return;
        }
        let more = (more * window.scale_factor()).round() as i32;
        let now = rect(window);
        let to = Rect {
            y: now.y - more,
            h: now.h + more,
            ..now
        };
        place(window, self.screen().map_or(to, |s| dock::on_screen(to, s)));
    }

    fn screen(&self) -> Option<Rect> {
        let screen = self.main.window().with_winit_window(|w| {
            let screen = w.current_monitor().or_else(|| w.primary_monitor())?;
            Some((screen.position(), screen.size()))
        });
        screen.flatten().map(|(at, size)| Rect {
            x: at.x,
            y: at.y,
            w: size.width as i32,
            h: size.height as i32,
        })
    }

    pub fn split_or_join(&mut self) {
        if self.place != Place::Inside {
            self.join();
        } else if self.main.window().is_maximized() {
            self.main.window().set_maximized(false);
            later(RESTORE, App::split);
        } else {
            self.split();
        }
    }

    fn split(&mut self) {
        if self.place != Place::Inside {
            return;
        }
        let scale = self.main.window().scale_factor();
        let whole = rect(self.main.window());
        let (list, mut chat) = dock::split(whole, self.keep(), self.side());
        chat.w = chat.w.max((MIN_CHAT * scale) as i32);
        self.keep_draft();
        self.chat_size = (chat.w as f32 / scale, chat.h as f32 / scale);
        self.place = Place::Outside;
        self.show_talk();
        // Known before it appears, so it doesn't flash somewhere else.
        let window = self.chat.window();
        window.set_size(PhysicalSize::new(chat.w as u32, chat.h as u32));
        window.set_position(PhysicalPosition::new(chat.x, chat.y));
        let _ = self.chat.show();
        show_scale(self);
        place(self.chat.window(), chat);
        self.chat.window().with_winit_window(finish);
        place(self.main.window(), list);
    }

    pub fn join(&mut self) {
        if self.place == Place::Inside {
            return;
        }
        if self.place == Place::Outside {
            self.keep_draft();
        }
        let scale = self.main.window().scale_factor();
        let chat = Rect {
            w: (self.chat_size.0 * scale).round() as i32,
            h: (self.chat_size.1 * scale).round() as i32,
            ..Rect::default()
        };
        let whole = dock::join(self.list_part(), chat, self.side());
        let whole = match self.screen() {
            Some(screen) => dock::on_screen(whole, screen),
            None => whole,
        };
        self.place = Place::Inside;
        self.snapped = false;
        Question::get(&self.chat).set_open(false);
        self.show_talk();
        place(self.main.window(), whole);
        later(HANDOVER, |app| {
            if app.place == Place::Inside {
                let _ = app.chat.hide();
            }
        });
    }

    pub fn close_chat(&mut self) {
        if self.place != Place::Outside {
            return;
        }
        self.drag = None;
        self.keep_draft();
        self.place = Place::Closed;
        Question::get(&self.chat).set_open(false);
        self.show_talk();
        let _ = self.chat.hide();
    }

    /// The split chat was resized by hand.
    pub fn note_chat_size(&mut self) {
        let window = self.chat.window();
        if self.place == Place::Outside && !window.is_maximized() && !window.is_minimized() {
            let (size, scale) = (window.size(), window.scale_factor());
            self.chat_size = (size.width as f32 / scale, size.height as f32 / scale);
        }
    }

    // ---- dragging

    pub fn grab(&mut self, which: Which) {
        if !self.window(which).is_maximized() {
            self.drag = Some(Drag::Move {
                which,
                from: self.pointer,
                start: rect(self.window(which)),
            });
        }
    }

    /// The top line of the chat was pressed, in the window that shows it.
    pub fn grab_talk(&mut self) {
        match self.place {
            Place::Inside if !self.main.window().is_maximized() => {
                self.drag = Some(Drag::Pull { from: self.pointer });
            }
            Place::Outside => self.grab(Which::Chat),
            _ => {}
        }
    }

    pub fn pointed(&mut self, at: (i32, i32)) {
        self.pointer = at;
        match self.drag {
            Some(Drag::Pull { from }) => {
                let scale = self.main.window().scale_factor();
                if dock::pulled(at.0 - from.0, at.1 - from.1, scale) {
                    soon(App::pull_out);
                }
            }
            Some(Drag::Move { which, from, start }) => {
                let mut to = start.moved_by(at.0 - from.0, at.1 - from.1);
                if which == Which::Chat {
                    let scale = self.chat.window().scale_factor();
                    let snap = dock::snap(self.list_part(), to, self.side(), scale);
                    self.snapped = snap.is_some();
                    let (dx, dy) = snap.unwrap_or_default();
                    to = to.moved_by(dx, dy);
                }
                place(self.window(which), to);
            }
            None => {}
        }
    }

    /// The window that was pressed keeps getting the pointer, and the split chat follows it.
    fn pull_out(&mut self) {
        let Some(Drag::Pull { from }) = self.drag else {
            return;
        };
        self.split();
        self.drag = Some(Drag::Move {
            which: Which::Chat,
            from,
            start: rect(self.chat.window()),
        });
        self.pointed(self.pointer);
    }

    pub fn let_go(&mut self) {
        let dragged = self.drag.take();
        if std::mem::take(&mut self.snapped) && dragged.is_some() {
            soon(App::join);
        }
    }

    pub fn maximize(&mut self, which: Which) {
        self.drag = None;
        let window = self.window(which);
        window.set_maximized(!window.is_maximized());
    }

    /// `layout` is 1 for the side list and 2 for the shelf on top.
    pub fn show_layout(&mut self, layout: i32) {
        self.main.set_layout(layout);
        for options in self.options() {
            options.set_layout(layout);
        }
        if self.place != Place::Inside {
            // Alone, a shelf is wide and low, and a list is narrow and high.
            let scale = self.main.window().scale_factor();
            let part = self.list_part();
            let alone = match self.side() {
                Side::Right => Rect {
                    h: (ALONE_HIGH * scale) as i32,
                    ..part
                },
                Side::Below => Rect {
                    w: (ALONE_WIDE * scale) as i32,
                    ..part
                },
            };
            place(self.main.window(), alone);
            if self.place == Place::Outside && !self.chat.window().is_maximized() {
                // The list changed its shape, so the chat moves out of its way.
                let gap = (GAP * scale) as i32;
                let chat = dock::beside(alone, rect(self.chat.window()), self.side(), gap);
                let chat = self.screen().map_or(chat, |s| dock::on_screen(chat, s));
                place(self.chat.window(), chat);
            }
        }
    }
}

/// What Windows does only when asked: round the corners of a window without a system frame, and show
/// the program's icon for it in the taskbar.
#[cfg(windows)]
pub fn finish(window: &RealWindow) {
    use winit::platform::windows::{CornerPreference, IconExtWindows, WindowExtWindows};
    use winit::window::Icon;
    window.set_corner_preference(CornerPreference::RoundSmall);
    // `build.rs` put it there. Without a size, Windows would scale the wrong picture.
    let icon = |size: f64| {
        let size = (size * window.scale_factor()).round() as u32;
        Icon::from_resource(1, Some(winit::dpi::PhysicalSize::new(size, size))).ok()
    };
    window.set_window_icon(icon(16.0));
    window.set_taskbar_icon(icon(32.0));
}

#[cfg(not(windows))]
pub fn finish(_: &RealWindow) {}

/// Hears when the program ends, however that came about.
pub struct Ending;

impl CustomApplicationHandler for Ending {
    fn exiting(&mut self, _: &ActiveEventLoop) -> EventResult {
        with_app(App::end_now);
        EventResult::Propagate
    }
}

/// Follows the pointer and the keyboard focus.
pub fn listen(window: &slint::Window, which: Which) {
    window.on_winit_window_event(move |window, event| {
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                let at = window.position();
                let pointer = (
                    at.x + position.x.round() as i32,
                    at.y + position.y.round() as i32,
                );
                with_app(|app| app.pointed(pointer));
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => with_app(App::let_go),
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Right,
                ..
            } => soon(move |app| app.right_click(which)),
            WindowEvent::Focused(focused) => {
                let focused = *focused;
                soon(move |app| app.focus(which, focused));
            }
            WindowEvent::HoveredFile(_) => with_app(|app| app.hold(which, true)),
            WindowEvent::HoveredFileCancelled => with_app(|app| app.hold(which, false)),
            WindowEvent::DroppedFile(path) => {
                with_app(|app| app.drop_file(which, path.clone()));
            }
            WindowEvent::Resized(_) if which == Which::Chat => soon(App::note_chat_size),
            WindowEvent::ScaleFactorChanged { .. } => {
                window.with_winit_window(finish);
                soon(show_scale);
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

/// Applies the interface size to both windows. They grow or shrink with it, so everything fits.
pub fn show_scale(app: &mut App) {
    // My choice comes on top of the display's own scaling.
    let zoom = f32::from(app.talks.look.now.zoom) / 100.0;
    for which in [Which::Main, Which::Chat] {
        let window = app.window(which);
        // Slint's own setting for trying other scales. If it is set, it stands for the display.
        let forced = std::env::var("SLINT_SCALE_FACTOR").ok();
        let forced = forced.and_then(|v| v.parse::<f32>().ok());
        let real = window.with_winit_window(|w| w.scale_factor() as f32);
        // Without a real window yet, there is nothing to change.
        let Some(display) = forced.or(real) else {
            continue;
        };
        let (before, wanted) = (window.scale_factor(), display * zoom);
        if (before - wanted).abs() > 0.001 {
            let size = window.size();
            let grown = |v: u32| (v as f32 * wanted / before).round() as u32;
            window.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged {
                scale_factor: wanted,
            });
            window.set_size(PhysicalSize::new(grown(size.width), grown(size.height)));
        }
    }
    Art::get(&app.main).set_scale(app.main.window().scale_factor());
    Art::get(&app.chat).set_scale(app.chat.window().scale_factor());
}

pub fn center(app: &App) {
    let mut whole = rect(app.main.window());
    if let Some(screen) = app.screen() {
        (whole.w, whole.h) = (whole.w.min(screen.w), whole.h.min(screen.h));
        whole.x = screen.x + (screen.w - whole.w) / 2;
        whole.y = screen.y + (screen.h - whole.h) / 2;
    }
    place(app.main.window(), whole);
}
