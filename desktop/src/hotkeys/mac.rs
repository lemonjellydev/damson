//! Carbon registers and reports hot keys on the main thread.
#![expect(unsafe_code, reason = "Call the C functions in mac.c")]

use super::{Backend, Id, report};
use crate::keys::{ALT, Chord, PRIMARY, SECONDARY, SHIFT};
use std::ffi::c_void;

unsafe extern "C" {
    fn damson_hotkey_code(character: u16) -> i32;
    fn damson_hotkey_register(
        id: u32,
        code: u32,
        modifiers: u32,
        callback: extern "C" fn(u32, bool),
    ) -> *mut c_void;
    fn damson_hotkey_release(key: *mut c_void);
    fn damson_hotkey_down(code: u32) -> bool;
}

/// Modifier bits from `Events.h`.
const COMMAND: u32 = 1 << 8;
const SHIFT_KEY: u32 = 1 << 9;
const OPTION: u32 = 1 << 11;
const CONTROL: u32 = 1 << 12;

/// `kVK_F1` to `kVK_F20` from `Events.h`.
const FUNCTION_KEYS: [u32; 20] = [
    0x7a, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6d, 0x67, 0x6f, 0x69, 0x6b, 0x71, 0x6a,
    0x40, 0x4f, 0x50, 0x5a,
];

/// The window library has no Insert key on macOS.
const NAMED: [(&str, u32); 10] = [
    ("Up", 0x7e),
    ("Down", 0x7d),
    ("Left", 0x7b),
    ("Right", 0x7c),
    ("Home", 0x73),
    ("End", 0x77),
    ("PageUp", 0x74),
    ("PageDown", 0x79),
    ("Delete", 0x75),
    ("Space", 0x31),
];

struct Key {
    id: Id,
    code: u32,
    native: *mut c_void,
}

/// Carbon is not thread safe. The pointers keep this value on the UI thread.
#[derive(Default)]
pub struct System(Vec<Key>);

impl System {
    pub fn new() -> Self {
        Self::default()
    }
}

extern "C" fn hear(id: u32, down: bool) {
    if let Ok(id) = Id::try_from(id) {
        report(id, down);
    }
}

/// Position of a key in the current keyboard layout. A later change of the
/// layout doesn't move an active registration.
fn code(chord: &Chord) -> Option<u32> {
    if let Some(number) = chord.function_key() {
        return FUNCTION_KEYS.get(usize::from(number) - 1).copied();
    }
    if let Some((_, code)) = NAMED.iter().find(|(name, _)| *name == chord.key) {
        return Some(*code);
    }
    let character = u16::try_from(u32::from(chord.character()?)).ok()?;
    // SAFETY: The function reads the current layout and retains nothing.
    u32::try_from(unsafe { damson_hotkey_code(character) }).ok()
}

fn modifiers(chord: &Chord) -> u32 {
    let bits = [
        (PRIMARY, COMMAND),
        (SHIFT, SHIFT_KEY),
        (ALT, OPTION),
        (SECONDARY, CONTROL),
    ];
    let held = bits.iter().filter(|(own, _)| chord.modifiers & own != 0);
    held.fold(0, |all, (_, native)| all | native)
}

impl Backend for System {
    fn register(&mut self, id: Id, chord: &Chord) -> bool {
        if cfg!(test) {
            return false;
        }
        let Some(code) = code(chord) else {
            return false;
        };
        // SAFETY: This runs on the main thread. `hear` stays valid for the
        // lifetime of the process and accepts any number.
        let native = unsafe { damson_hotkey_register(id.into(), code, modifiers(chord), hear) };
        if native.is_null() {
            return false;
        }
        self.0.push(Key { id, code, native });
        true
    }

    fn release(&mut self, id: Id) {
        if let Some(at) = self.0.iter().position(|key| key.id == id) {
            // SAFETY: This runs on the main thread and releases each key once.
            unsafe { damson_hotkey_release(self.0.swap_remove(at).native) }
        }
    }

    fn modifier_down(&self, modifier: u8) -> bool {
        // Left and right virtual key codes in Carbon's Events.h.
        let (left, right) = match modifier {
            PRIMARY => (0x37, 0x36),
            SHIFT => (0x38, 0x3c),
            ALT => (0x3a, 0x3d),
            SECONDARY => (0x3b, 0x3e),
            _ => return false,
        };
        // SAFETY: Both codes name a modifier required by this registration.
        unsafe { damson_hotkey_down(left) || damson_hotkey_down(right) }
    }

    fn down(&self, id: Id) -> bool {
        let key = self.0.iter().find(|key| key.id == id);
        // SAFETY: The function reads the state of one key.
        key.is_some_and(|key| unsafe { damson_hotkey_down(key.code) })
    }
}
