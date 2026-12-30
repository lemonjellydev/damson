//! Windows shows the text of a notification area icon as a banner. The icon exists
//! only as long as its banner, so nothing stays in the notification center.
#![expect(
    unsafe_code,
    reason = "Show banners and play sounds through the Windows SDK"
)]

use super::picked;
use crate::faces::Cut;
use image::RgbaImage;
use std::cell::RefCell;
use std::ptr::{null, null_mut};
use windows::Win32::Media::Audio::{
    PlaySoundW, SND_ASYNC, SND_FLAGS, SND_LOOP, SND_MEMORY, SND_NODEFAULT,
};
use windows::core::PCWSTR;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::Shell::{
    DefSubclassProc, ExtractIconExW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_LARGE_ICON,
    NIIF_NOSOUND, NIIF_RESPECT_QUIET_TIME, NIIF_USER, NIM_ADD, NIM_DELETE, NIN_BALLOONHIDE,
    NIN_BALLOONTIMEOUT, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, SetWindowSubclass,
    Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, CreateWindowExW, DestroyIcon, HICON, HWND_MESSAGE, LR_DEFAULTCOLOR,
    WM_APP,
};
use windows_sys::core::w;

const REPORT: u32 = WM_APP + 1;

/// The system shows about 40 pixels at the usual scale and more on finer screens.
pub const PICTURE: Cut = Cut {
    size: 96,
    radius: 12,
    gray: false,
};

struct Icon {
    window: HWND,
    picture: HICON,
    /// Profile picture in the current banner, or null.
    face: HICON,
    /// Changes with every banner, so a late report about an old one has no effect.
    number: u32,
    /// Banner on the screen. A later one takes its place.
    shown: Option<String>,
}

thread_local! {
    static ICON: RefCell<Option<Icon>> = const { RefCell::new(None) };
}

pub fn start() {
    // SAFETY: The predefined class needs no registration. The window belongs to the
    // UI thread, whose event loop dispatches its messages until the process ends.
    let window = unsafe {
        CreateWindowExW(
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
        )
    };
    // SAFETY: The procedure is a static function and uses no reference data.
    if window.is_null() || unsafe { SetWindowSubclass(window, Some(report), 1, 0) } == 0 {
        return;
    }
    ICON.set(Some(Icon {
        window,
        picture: picture(),
        face: null_mut(),
        number: 0,
        shown: None,
    }));
}

/// The icon of this program. A banner without one still has its text.
fn picture() -> HICON {
    use std::os::windows::ffi::OsStrExt;
    let mut icon = null_mut();
    if let Ok(path) = std::env::current_exe() {
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: The path ends with NUL and there is room for one large icon.
        unsafe { ExtractIconExW(path.as_ptr(), 0, &mut icon, null_mut(), 1) };
    }
    icon
}

/// An icon in memory: a header, the pixels from the last row to the first as BGRA,
/// and an empty mask, because the pixels have transparency.
fn face(picture: &RgbaImage) -> HICON {
    const HEADER: u32 = 40;
    let (width, height) = picture.dimensions();
    let mask = width.div_ceil(32) * 4 * height;
    let mut icon = Vec::with_capacity((HEADER + width * height * 4 + mask) as usize);
    // The height counts the mask as well. One plane with 32 bits follows.
    for part in [HEADER, width, height * 2, 32 << 16 | 1, 0, 0, 0, 0, 0, 0] {
        icon.extend(part.to_le_bytes());
    }
    for row in picture.rows().rev() {
        icon.extend(row.flat_map(|p| [p.0[2], p.0[1], p.0[0], p.0[3]]));
    }
    icon.resize(icon.len() + mask as usize, 0);
    let (width, height) = (width as i32, height as i32);
    // SAFETY: The slice is a complete icon of this size and is only read during the call.
    // The version number is the only one that Windows knows.
    unsafe {
        CreateIconFromResourceEx(
            icon.as_ptr(),
            icon.len() as u32,
            1,
            0x0003_0000,
            width,
            height,
            LR_DEFAULTCOLOR,
        )
    }
}

fn data(icon: &Icon) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: icon.window,
        uID: icon.number,
        ..Default::default()
    }
}

/// Copy as many whole characters as fit before the final NUL.
fn copy(text: &str, into: &mut [u16]) {
    let mut at = 0;
    for c in text.chars().filter(|c| *c != '\0') {
        let end = at + c.len_utf16();
        if end >= into.len() {
            break;
        }
        c.encode_utf16(&mut into[at..end]);
        at = end;
    }
}

pub fn show(
    id: &str,
    title: &str,
    text: &str,
    picture: Option<&RgbaImage>,
    sound: Option<&'static [u8]>,
) {
    ICON.with_borrow_mut(|icon| {
        let Some(icon) = icon else {
            return;
        };
        remove(icon);
        icon.number = icon.number.wrapping_add(1);
        let mut data = data(icon);
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_INFO;
        data.uCallbackMessage = REPORT;
        data.hIcon = icon.picture;
        data.dwInfoFlags = NIIF_NOSOUND | NIIF_RESPECT_QUIET_TIME;
        // Without a picture there is only the small icon of the app beside its name.
        icon.face = picture.map_or(null_mut(), face);
        if !icon.face.is_null() {
            data.hBalloonIcon = icon.face;
            data.dwInfoFlags |= NIIF_USER | NIIF_LARGE_ICON;
        }
        copy("Damson", &mut data.szTip);
        copy(title, &mut data.szInfoTitle);
        copy(text, &mut data.szInfo);
        // SAFETY: The structure is complete and is only read during the call.
        if unsafe { Shell_NotifyIconW(NIM_ADD, &data) } != 0 {
            icon.shown = Some(id.to_owned());
        } else {
            drop_face(icon);
        }
    });
    if let Some(sound) = sound {
        play(sound, false);
    }
}

pub fn clear(id: &str) {
    ICON.with_borrow_mut(|icon| {
        if let Some(icon) = icon.as_mut().filter(|i| i.shown.as_deref() == Some(id)) {
            remove(icon);
        }
    });
}

fn remove(icon: &mut Icon) -> Option<String> {
    let shown = icon.shown.take()?;
    // SAFETY: Identifies the icon by its window and number.
    unsafe { Shell_NotifyIconW(NIM_DELETE, &data(icon)) };
    drop_face(icon);
    Some(shown)
}

fn drop_face(icon: &mut Icon) {
    let face = std::mem::replace(&mut icon.face, null_mut());
    if !face.is_null() {
        // SAFETY: Created by `face` and no longer in use by a banner.
        unsafe { DestroyIcon(face) };
    }
}

unsafe extern "system" fn report(
    window: HWND,
    message: u32,
    first: WPARAM,
    second: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if message == REPORT {
        let event = second as u32;
        if matches!(
            event,
            NIN_BALLOONUSERCLICK | NIN_BALLOONTIMEOUT | NIN_BALLOONHIDE
        ) {
            // Removing the icon can report again while this borrow is held.
            let shown = ICON.with(|icon| {
                let mut icon = icon.try_borrow_mut().ok()?;
                icon.as_mut()
                    .filter(|i| i.number as WPARAM == first)
                    .and_then(remove)
            });
            if let Some(id) = shown.filter(|_| event == NIN_BALLOONUSERCLICK) {
                picked(id);
            }
        }
        return 0;
    }
    // SAFETY: Passes on the arguments of this message.
    unsafe { DefSubclassProc(window, message, first, second) }
}

pub fn play(wav: &'static [u8], repeat: bool) {
    let flags = SND_MEMORY | SND_ASYNC | SND_NODEFAULT;
    let flags = if repeat { flags | SND_LOOP } else { flags };
    // SAFETY: With `SND_MEMORY` the pointer is the data, which is static.
    let _ = unsafe { PlaySoundW(PCWSTR(wav.as_ptr().cast()), None, flags) };
}

pub fn hush() {
    // SAFETY: Without a sound this stops the current one.
    let _ = unsafe { PlaySoundW(PCWSTR::null(), None, SND_FLAGS(0)) };
}

/// The title of the window has the number.
pub fn badge(_: u32) {}
