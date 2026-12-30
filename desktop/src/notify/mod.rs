//! Shows banners, plays sounds and asks for attention through the system.
//! Nothing happens before `start`, so windows can be tested without alerts.

#[cfg(target_os = "macos")]
mod mac;
mod tone;
#[cfg(windows)]
mod win32;
#[cfg(target_os = "macos")]
use mac as system;
#[cfg(windows)]
use win32 as system;

use crate::alerts::{Key, Steps};
use crate::app::soon;
use crate::faces::Faces;
use slint::winit_030::{WinitWindowAccessor, winit::window::UserAttentionType};
use std::cell::RefCell;

struct Notifier {
    /// The system can return a banner from an earlier run or another open profile.
    run: String,
    ringing: bool,
    unread: u32,
}

thread_local! {
    static NOTIFIER: RefCell<Option<Notifier>> = const { RefCell::new(None) };
}

/// Other systems have no alerts yet.
#[cfg(not(any(windows, target_os = "macos")))]
mod system {
    use crate::faces::Cut;
    pub const PICTURE: Cut = Cut {
        size: 1,
        radius: 0,
        gray: false,
    };
    pub fn start() {}
    pub fn show(_: &str, _: &str, _: &str, _: Option<&image::RgbaImage>, _: Option<&'static [u8]>) {
    }
    pub fn clear(_: &str) {}
    pub fn play(_: &'static [u8], _: bool) {}
    pub fn hush() {}
    pub fn badge(_: u32) {}
}

pub fn start() {
    let since = std::time::SystemTime::UNIX_EPOCH.elapsed();
    let run = format!("{:x}-", since.unwrap_or_default().as_nanos());
    NOTIFIER.set(Some(Notifier {
        run,
        ringing: false,
        unread: 0,
    }));
    system::start();
}

/// `ring` repeats a sound until a later call without it.
pub fn apply(steps: &Steps, ring: bool, unread: u32, faces: &Faces, window: &slint::Window) {
    NOTIFIER.with_borrow_mut(|notifier| {
        let Some(notifier) = notifier else {
            return;
        };
        let id = |key: &Key| notifier.run.clone() + &key.id();
        for key in &steps.clear {
            system::clear(&id(key));
        }
        // One sound for the first banner, or without a banner.
        let mut sound = steps.sound.then(tone::message);
        for banner in &steps.show {
            let face = banner.friend.and_then(|f| faces.still(f, system::PICTURE));
            let (id, sound) = (id(&banner.key), sound.take());
            system::show(&id, &banner.title, &banner.text, face.as_ref(), sound);
        }
        if let Some(sound) = sound {
            system::play(sound, false);
        }
        if ring != notifier.ringing {
            notifier.ringing = ring;
            if ring {
                system::play(tone::call(), true);
            } else {
                system::hush();
            }
        }
        if unread != notifier.unread {
            notifier.unread = unread;
            system::badge(unread);
        }
        if steps.nudge {
            // macOS can't cancel the stronger kind when a call ends.
            let kind = Some(UserAttentionType::Informational);
            window.with_winit_window(|w| w.request_user_attention(kind));
        }
    });
}

/// Remove everything this run has shown before the process ends.
pub fn stop(shown: &[Key]) {
    if let Some(notifier) = NOTIFIER.take() {
        for key in shown {
            system::clear(&(notifier.run.clone() + &key.id()));
        }
        system::hush();
        system::badge(0);
    }
}

/// The user picked a banner. The system can report this on any thread.
fn picked(id: String) {
    soon(move |app| {
        let run = NOTIFIER.with_borrow(|n| n.as_ref().map(|n| n.run.clone()));
        if let Some(key) = run.and_then(|run| id.strip_prefix(&run).map(str::to_owned)) {
            app.open_alert(&key);
        }
    });
}

/// The system reported whether it shows banners of this app.
#[cfg(target_os = "macos")]
fn permitted(yes: bool) {
    soon(move |app| app.alerts_permitted(yes));
}
