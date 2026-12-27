//! Coordinates native window placement, focus and pointer capture while the chat
//! detaches or docks. The `dock` module computes geometry in physical pixels.
//! back beside the list and joins again.

use crate::app::{App, ask_app, later, soon, with_app};
use crate::dock::{self, Rect, Side};
use crate::keys;
use crate::link::Layout;
use crate::screens::View;
use crate::{Art, Question};
use slint::winit_030::{CustomApplicationHandler, EventResult, WinitWindowAccessor, winit};
use slint::{ComponentHandle, Global, PhysicalPosition, PhysicalSize};
use std::time::Duration;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::KeyLocation;
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::window::Window as RealWindow;

/// Minimum chat width in logical pixels. Keep in sync with `windows.slint`.
const MIN_CHAT: f32 = 280.0;
/// Default standalone list height and shelf width in logical pixels.
const ALONE_HIGH: f32 = 600.0;
const ALONE_WIDE: f32 = 640.0;
/// Leave more than the snap tolerance after a layout change to avoid
/// immediately docking a deliberately detached chat.
const GAP: f32 = 24.0;
/// Initial size of the window for a watched screen, in logical pixels.
const SCREEN: (f32, f32) = (642.0, 389.0);
/// Allow the main window to repaint before hiding the detached chat.
const HANDOVER: Duration = Duration::from_millis(60);
/// Delay repositioning until the window exits maximized mode.
const RESTORE: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Which {
    Main,
    Chat,
    /// A watched screen, in its own window or covering the display.
    Screen,
}

/// Current host of the conversation pane.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Place {
    Inside,
    Outside,
    Closed,
}

#[derive(Clone, Copy)]
pub enum Drag {
    /// A header press remains a candidate for detachment until the drag threshold is crossed.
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
            Which::Screen => self.screen_window.window(),
        }
    }

    pub fn side(&self) -> Side {
        match self.talks.look.now.layout {
            Layout::Shelf => Side::Below,
            Layout::List => Side::Right,
        }
    }

    /// Contact list extent in physical pixels within the combined window.
    fn keep(&self) -> i32 {
        (self.main.get_keep() * self.main.window().scale_factor()).round() as i32
    }

    /// Compute the list bounds from the current combined window geometry.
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

    /// Expand a standalone horizontal list upward when the call strip appears
    /// to preserve the docking edge of the chat below it.
    pub fn make_room(&self, more: f32) {
        let window = self.main.window();
        if more == 0.0 || self.place == Place::Inside || self.side() != Side::Below {
            return;
        }
        place(window, self.raised(rect(window), more));
    }

    /// Add logical pixels at the top of a horizontal list, within the screen.
    fn raised(&self, list: Rect, more: f32) -> Rect {
        let more = (more * self.main.window().scale_factor()).round() as i32;
        let list = dock::grow_up(list, more);
        self.screen().map_or(list, |s| dock::on_screen(list, s))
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
        let (mut list, mut chat) = dock::split(whole, self.keep(), self.side());
        chat.w = chat.w.max((MIN_CHAT * scale) as i32);
        self.keep_draft();
        self.chat_size = (chat.w as f32 / scale, chat.h as f32 / scale);
        let strip = self.main.get_call();
        self.place = Place::Outside;
        self.show_talk();
        if self.side() == Side::Below {
            // The detached list shows the current call as well. Without room
            // above, move the chat instead of covering its title bar.
            list = self.raised(list, self.main.get_call() - strip);
            chat.y = chat.y.max(list.bottom());
        }
        // Position the detached window before showing it to prevent a visible jump.
        let window = self.chat.window();
        window.set_size(PhysicalSize::new(chat.w as u32, chat.h as u32));
        window.set_position(PhysicalPosition::new(chat.x, chat.y));
        let _ = self.chat.show();
        show_scale(self);
        place(self.chat.window(), chat);
        self.chat.window().with_winit_window(finish);
        // Slint applies the lower limit for the list after this call returns.
        // Windows would clamp the resize below to the limit still in effect.
        self.main
            .window()
            .with_winit_window(|w| w.set_min_inner_size(None::<winit::dpi::PhysicalSize<u32>>));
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
        let (mut list, strip) = (self.list_part(), self.main.get_call());
        self.place = Place::Inside;
        self.snapped = false;
        Question::get(&self.chat).set_open(false);
        self.show_talk();
        if self.side() == Side::Below {
            // The open conversation can take over the call from the list.
            let more = (self.main.get_call() - strip) * scale;
            list = dock::grow_up(list, more.round() as i32);
        }
        let whole = dock::join(list, chat, self.side());
        let whole = match self.screen() {
            Some(screen) => dock::on_screen(whole, screen),
            None => whole,
        };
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

    /// Record the resized dimensions for the next layout transition.
    pub fn note_chat_size(&mut self) {
        let window = self.chat.window();
        if self.place == Place::Outside && !window.is_maximized() && !window.is_minimized() {
            let (size, scale) = (window.size(), window.scale_factor());
            self.chat_size = (size.width as f32 / scale, size.height as f32 / scale);
        }
    }

    // Watched screen

    /// Present a watched screen outside the panel, or hide its window again.
    pub fn place_screen(&mut self, view: View) {
        let before = std::mem::replace(&mut self.viewer, view);
        if before == view {
            return;
        }
        let covers = |view| matches!(view, View::Full { .. });
        let window = self.screen_window.window();
        if before == View::Inline {
            // Full screen from the panel covers the display of the main window.
            let last = self
                .screen_at
                .filter(|at| view == View::Apart && self.reachable(*at));
            let at = last.unwrap_or_else(|| self.beside_main());
            // The system reports a covered window again if it still is.
            self.away[Which::Screen as usize] = false;
            place(window, at);
            let _ = self.screen_window.show();
            show_scale(self);
            // Scaling keeps the logical size, but `at` is already final.
            let window = self.screen_window.window();
            place(window, at);
            window.set_minimized(false);
            window.with_winit_window(finish);
            self.show_picture();
        } else if before == View::Apart && !window.is_maximized() && !window.is_minimized() {
            self.screen_at = Some(rect(window));
        }
        let window = self.screen_window.window();
        if covers(before) != covers(view) {
            cover(window, covers(view));
        }
        if view == View::Inline {
            self.drag.take_if(
                |drag| matches!(drag, Drag::Move { which, .. } if *which == Which::Screen),
            );
            let _ = self.screen_window.hide();
        }
    }

    /// Whether the title bar is on a display. One can have been disconnected.
    fn reachable(&self, at: Rect) -> bool {
        let inside = |from: i32, size: u32, at: i32| (from..from + size as i32).contains(&at);
        let found = self.main.window().with_winit_window(|w| {
            w.available_monitors().any(|screen| {
                let (from, size) = (screen.position(), screen.size());
                inside(from.x, size.width, at.x + at.w / 2) && inside(from.y, size.height, at.y)
            })
        });
        found != Some(false)
    }

    /// First position of the additional window, next to the main one if there is room.
    fn beside_main(&self) -> Rect {
        let window = self.main.window();
        let scale = window.scale_factor();
        let own = Rect {
            w: (SCREEN.0 * scale).round() as i32,
            h: (SCREEN.1 * scale).round() as i32,
            ..Rect::default()
        };
        let at = dock::beside(rect(window), own, Side::Right, (GAP * scale) as i32);
        self.screen().map_or(at, |s| dock::on_screen(at, s))
    }

    // Window dragging

    pub fn grab(&mut self, which: Which) {
        if !self.window(which).is_maximized() {
            self.drag = Some(Drag::Move {
                which,
                from: self.pointer,
                start: rect(self.window(which)),
            });
        }
    }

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

    /// Pointer events stay with the pressed window even when a different window moves.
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

    /// Layout indices correspond to the vertical list (1) and horizontal shelf (2).
    pub fn show_layout(&mut self, layout: i32) {
        self.main.set_layout(layout);
        for options in self.options() {
            options.set_layout(layout);
        }
        if self.place != Place::Inside {
            // Restore the default height for a side list or width for a horizontal shelf.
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
                // Move the detached chat clear of the new list bounds.
                let gap = (GAP * scale) as i32;
                let chat = dock::beside(alone, rect(self.chat.window()), self.side(), gap);
                let chat = self.screen().map_or(chat, |s| dock::on_screen(chat, s));
                place(self.chat.window(), chat);
            }
        }
    }
}

/// Cover the whole display. Native full screen on macOS moves the window to a
/// space of its own, and the transition continues after the call returns.
/// Hiding the window during it could leave that space behind.
#[cfg(target_os = "macos")]
fn cover(window: &slint::Window, on: bool) {
    use winit::platform::macos::WindowExtMacOS;
    window.with_winit_window(|w| {
        // Winit panics if the window isn't on a display.
        if !on || w.current_monitor().is_some() {
            w.set_simple_fullscreen(on);
        }
    });
}

#[cfg(not(target_os = "macos"))]
fn cover(window: &slint::Window, on: bool) {
    window.set_fullscreen(on);
}

/// Configure rounded corners for the undecorated Windows frame and load
/// the embedded application icon for the taskbar.
#[cfg(windows)]
pub fn finish(window: &RealWindow) {
    use winit::platform::windows::{CornerPreference, IconExtWindows, WindowExtWindows};
    use winit::window::Icon;
    window.set_corner_preference(CornerPreference::RoundSmall);
    // Request the target size explicitly from the icon group embedded by `build.rs`.
    let icon = |size: f64| {
        let size = (size * window.scale_factor()).round() as u32;
        Icon::from_resource(1, Some(winit::dpi::PhysicalSize::new(size, size))).ok()
    };
    window.set_window_icon(icon(16.0));
    window.set_taskbar_icon(icon(32.0));
}

#[cfg(not(windows))]
pub fn finish(_: &RealWindow) {}

/// Handle system termination even when no close request reaches the window.
pub struct Ending;

impl CustomApplicationHandler for Ending {
    fn exiting(&mut self, _: &ActiveEventLoop) -> EventResult {
        with_app(App::end_now);
        EventResult::Propagate
    }
}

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
            WindowEvent::Occluded(hidden) => {
                let hidden = *hidden;
                with_app(|app| app.set_away(which, hidden));
            }
            // Windows reports a minimized window only through its empty size.
            WindowEvent::Resized(size) if cfg!(windows) => {
                let hidden = size.width == 0;
                with_app(|app| app.set_away(which, hidden));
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
            WindowEvent::ModifiersChanged(held) => {
                let held = held.state();
                with_app(|app| app.modifiers = held);
            }
            // Shortcuts work even if no control has the focus. Slint would
            // discard the key in that case.
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if event.state == ElementState::Pressed => {
                let plain = event.key_without_modifiers();
                let keypad = event.location == KeyLocation::Numpad;
                let used = ask_app(|app| {
                    let press = keys::press(&plain, &event.logical_key, app.modifiers, keypad);
                    app.press(press, event.repeat)
                });
                if used == Some(true) {
                    return EventResult::PreventDefault;
                }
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

/// Resize the windows proportionally to preserve their logical dimensions.
pub fn show_scale(app: &mut App) {
    // Combine profile zoom with the display scale exactly once.
    let zoom = f32::from(app.talks.look.now.zoom) / 100.0;
    for which in [Which::Main, Which::Chat, Which::Screen] {
        let window = app.window(which);
        // An explicit Slint scale override replaces the native display scale.
        let forced = std::env::var("SLINT_SCALE_FACTOR").ok();
        let forced = forced.and_then(|v| v.parse::<f32>().ok());
        let real = window.with_winit_window(|w| w.scale_factor() as f32);
        // Defer until the native window exists.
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
            if which == Which::Screen && matches!(app.viewer, View::Full { .. }) {
                // The window keeps covering the display and only its contents scale.
                let size = size.to_logical(wanted);
                window.dispatch_event(slint::platform::WindowEvent::Resized { size });
            } else {
                window.set_size(PhysicalSize::new(grown(size.width), grown(size.height)));
            }
        }
    }
    Art::get(&app.main).set_scale(app.main.window().scale_factor());
    Art::get(&app.chat).set_scale(app.chat.window().scale_factor());
    Art::get(&app.screen_window).set_scale(app.screen_window.window().scale_factor());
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
