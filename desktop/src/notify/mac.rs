#![expect(unsafe_code, reason = "Call the functions in mac.m")]

use super::{permitted, picked};
use crate::faces::Cut;
use image::{ImageFormat, RgbaImage};
use std::ffi::{CStr, CString, c_char};

/// The system draws it small and rounds the corners itself.
pub const PICTURE: Cut = Cut {
    size: 128,
    radius: 0,
    gray: false,
};

unsafe extern "C" {
    fn damson_notify_start(picked: extern "C" fn(*const c_char), permitted: extern "C" fn(bool));
    fn damson_notify_show(
        id: *const c_char,
        title: *const c_char,
        text: *const c_char,
        png: *const u8,
        length: usize,
        wav: *const u8,
        size: usize,
    );
    fn damson_notify_clear(id: *const c_char);
    fn damson_notify_play(wav: *const u8, size: usize, repeat: bool);
    fn damson_notify_hush();
    fn damson_notify_badge(count: u32);
}

extern "C" fn on_picked(id: *const c_char) {
    if !id.is_null() {
        // SAFETY: The caller passes a NUL-terminated string that outlives this call.
        let id = unsafe { CStr::from_ptr(id) };
        picked(id.to_string_lossy().into_owned());
    }
}

extern "C" fn on_permitted(yes: bool) {
    permitted(yes);
}

/// Names and messages can contain NUL, which would end the string early.
fn text(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}

pub fn start() {
    // SAFETY: Both callbacks are static functions that accept any thread.
    unsafe { damson_notify_start(on_picked, on_permitted) }
}

pub fn show(
    id: &str,
    title: &str,
    body: &str,
    face: Option<&RgbaImage>,
    sound: Option<&'static [u8]>,
) {
    let (id, title, body) = (text(id), text(title), text(body));
    let mut png = std::io::Cursor::new(Vec::new());
    // A banner without the picture still has its text.
    let drawn = face.is_some_and(|face| face.write_to(&mut png, ImageFormat::Png).is_ok());
    let png = if drawn { png.into_inner() } else { Vec::new() };
    let (wav, size) = sound.map_or((std::ptr::null(), 0), |s| (s.as_ptr(), s.len()));
    let (id, title, body) = (id.as_ptr(), title.as_ptr(), body.as_ptr());
    // SAFETY: The strings and the picture live until the function has copied them.
    // The sound is static, because it can play after this call.
    unsafe { damson_notify_show(id, title, body, png.as_ptr(), png.len(), wav, size) }
}

pub fn clear(id: &str) {
    let id = text(id);
    // SAFETY: As above.
    unsafe { damson_notify_clear(id.as_ptr()) }
}

pub fn play(wav: &'static [u8], repeat: bool) {
    // SAFETY: The data is static, so it outlives the sound.
    unsafe { damson_notify_play(wav.as_ptr(), wav.len(), repeat) }
}

pub fn hush() {
    // SAFETY: Takes no arguments. Called on the main thread.
    unsafe { damson_notify_hush() }
}

pub fn badge(count: u32) {
    // SAFETY: Takes a number. Called on the main thread.
    unsafe { damson_notify_badge(count) }
}
