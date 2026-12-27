//! Windows posts a registered shortcut to the message queue of the thread that
//! registered it. A separate thread keeps shortcuts working while the UI thread
//! runs a native dialog or a window drag.
#![expect(
    unsafe_code,
    reason = "Register shortcuts and read their messages through the Windows SDK"
)]

use super::{Backend, Id, report};
use crate::keys::{ALT, Chord, PRIMARY, SECONDARY, SHIFT};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::time::Duration;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey, VK_DELETE, VK_DOWN, VK_END, VK_F1, VK_HOME, VK_INSERT, VK_LEFT, VK_NEXT,
    VK_PRIOR, VK_RIGHT, VK_SPACE, VK_UP, VkKeyScanW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG, PostMessageW,
    WM_APP, WM_HOTKEY,
};
use windows_sys::core::w;

/// The thread answers immediately. A longer wait means that it ended.
const ANSWER: Duration = Duration::from_secs(1);

enum Order {
    Register {
        id: i32,
        modifiers: u32,
        key: u32,
        answer: SyncSender<bool>,
    },
    Release(i32),
}

struct Thread {
    /// Message-only window that wakes the thread, as an address so it can be sent.
    window: isize,
    orders: Sender<Order>,
}

impl Thread {
    fn start() -> Option<Self> {
        let (orders, inbox) = channel();
        let (ready, window) = sync_channel(1);
        std::thread::Builder::new()
            .spawn(move || listen(&ready, &inbox))
            .ok()?;
        let window = window.recv_timeout(ANSWER).ok().filter(|w| *w != 0)?;
        Some(Self { window, orders })
    }

    fn send(&self, order: Order) -> bool {
        // SAFETY: Posting to a window that no longer exists fails without effect.
        self.orders.send(order).is_ok()
            && unsafe { PostMessageW(self.window as HWND, WM_APP, 0, 0) } != 0
    }
}

fn listen(ready: &SyncSender<isize>, inbox: &Receiver<Order>) {
    // SAFETY: The predefined class needs no registration. The window belongs to
    // this thread, which reads its messages and destroys it.
    unsafe {
        let window = CreateWindowExW(
            0,
            w!("STATIC"),
            null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            null_mut(),
            null(),
        );
        if ready.send(window as isize).is_err() || window.is_null() {
            return;
        }
        let mut message = MSG::default();
        // Zero ends the loop, and -1 reports an invalid window.
        while GetMessageW(&mut message, window, 0, 0) > 0 {
            match message.message {
                WM_HOTKEY => {
                    if let Ok(id) = Id::try_from(message.wParam) {
                        report(id, true);
                    }
                }
                WM_APP => {
                    while let Ok(order) = inbox.try_recv() {
                        obey(window, order);
                    }
                }
                _ => {
                    DispatchMessageW(&message);
                }
            }
        }
        DestroyWindow(window);
    }
}

fn obey(window: HWND, order: Order) {
    // SAFETY: Only the thread that owns the window calls this.
    unsafe {
        match order {
            Order::Register {
                id,
                modifiers,
                key,
                answer,
            } => {
                let done = RegisterHotKey(window, id, modifiers, key) != 0;
                // The caller releases the number if it stopped waiting.
                let _ = answer.try_send(done);
            }
            Order::Release(id) => {
                UnregisterHotKey(window, id);
            }
        }
    }
}

#[derive(Default)]
pub struct System {
    /// Started with the first registration. The process end releases everything.
    thread: Option<Thread>,
    /// Virtual key codes of the current registrations.
    keys: Vec<(Id, u32)>,
}

impl System {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Virtual key code in the keyboard layout of the UI thread.
fn code(chord: &Chord) -> Option<u32> {
    if let Some(number) = chord.function_key() {
        return Some(u32::from(VK_F1) + u32::from(number) - 1);
    }
    let named = match chord.key.as_str() {
        "Up" => VK_UP,
        "Down" => VK_DOWN,
        "Left" => VK_LEFT,
        "Right" => VK_RIGHT,
        "Home" => VK_HOME,
        "End" => VK_END,
        "PageUp" => VK_PRIOR,
        "PageDown" => VK_NEXT,
        "Insert" => VK_INSERT,
        "Delete" => VK_DELETE,
        "Space" => VK_SPACE,
        _ => {
            let character = u16::try_from(u32::from(chord.character()?)).ok()?;
            // SAFETY: The function only reads the current layout.
            let found = unsafe { VkKeyScanW(character) };
            // The high byte holds modifiers needed to type the character. A plain
            // key has none, and -1 means that no key types it.
            return u32::try_from(found).ok().filter(|code| code >> 8 == 0);
        }
    };
    Some(u32::from(named))
}

fn modifiers(chord: &Chord) -> u32 {
    let bits = [
        (PRIMARY, MOD_CONTROL),
        (SHIFT, MOD_SHIFT),
        (ALT, MOD_ALT),
        (SECONDARY, MOD_WIN),
    ];
    let held = bits.iter().filter(|(own, _)| chord.modifiers & own != 0);
    held.fold(MOD_NOREPEAT, |all, (_, native)| all | native)
}

impl Backend for System {
    fn register(&mut self, id: Id, chord: &Chord) -> bool {
        if cfg!(test) {
            return false;
        }
        let Some(key) = code(chord) else {
            return false;
        };
        if self.thread.is_none() {
            self.thread = Thread::start();
        }
        let Some(thread) = &self.thread else {
            return false;
        };
        let (answer, done) = sync_channel(1);
        let order = Order::Register {
            id: id.into(),
            modifiers: modifiers(chord),
            key,
            answer,
        };
        let held = thread.send(order) && done.recv_timeout(ANSWER).unwrap_or(false);
        if held {
            self.keys.push((id, key));
        } else {
            // A late answer must not leave a registration behind.
            self.release(id);
        }
        held
    }

    fn release(&mut self, id: Id) {
        self.keys.retain(|(own, _)| *own != id);
        if let Some(thread) = &self.thread {
            thread.send(Order::Release(id.into()));
        }
    }

    fn modifier_down(&self, modifier: u8) -> bool {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_MENU, VK_SHIFT};
        let key = match modifier {
            PRIMARY => VK_CONTROL,
            SHIFT => VK_SHIFT,
            ALT => VK_MENU,
            // The Windows key is reserved and never registered.
            _ => return false,
        };
        // SAFETY: The virtual key covers either side of the required modifier.
        unsafe { GetAsyncKeyState(i32::from(key)) < 0 }
    }

    /// Windows reports no release of a registered shortcut. The function returns
    /// zero as well if the window in front belongs to a program with more rights.
    fn down(&self, id: Id) -> bool {
        let key = self.keys.iter().find(|(own, _)| *own == id);
        // SAFETY: The function reads the state of one key. The top bit is set
        // while the key is pressed.
        key.is_some_and(|(_, key)| unsafe { GetAsyncKeyState(*key as i32) } < 0)
    }
}
