//! Asynchronous native pickers for a single attachment or download directory.
//! The caller retains the original chat or offer while the dialog is open.

use std::path::PathBuf;

/// Whether this platform supports a native picker.
pub const READY: bool = cfg!(any(windows, target_os = "macos"));

type Answer = Box<dyn FnOnce(Option<PathBuf>) + Send>;

/// A successful launch schedules one callback, with `None` on cancellation.
/// A failed launch returns `false` without scheduling a callback.
pub fn ask(
    window: &slint::Window,
    folder: bool,
    answer: impl FnOnce(Option<PathBuf>) + Send + 'static,
) -> bool {
    system::ask(window, folder, Box::new(answer))
}

/// Native handle of a window that hosts a system dialog. Only Windows uses one,
/// and zero stands for no window.
#[cfg(windows)]
pub fn owner(window: &slint::Window) -> isize {
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = window.with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    });
    handle.flatten().unwrap_or(0)
}

#[cfg(not(windows))]
pub fn owner(_: &slint::Window) -> isize {
    0
}

#[cfg(target_os = "macos")]
mod system {
    use super::Answer;
    use block2::RcBlock;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSModalResponse, NSModalResponseOK, NSOpenPanel};
    use objc2_foundation::NSString;
    use std::cell::Cell;

    /// The standalone panel does not require a parent window.
    pub fn ask(_: &slint::Window, folder: bool, answer: Answer) -> bool {
        let Some(main) = MainThreadMarker::new() else {
            return false;
        };
        let panel = NSOpenPanel::openPanel(main);
        panel.setCanChooseFiles(!folder);
        panel.setCanChooseDirectories(folder);
        panel.setCanCreateDirectories(folder);
        panel.setAllowsMultipleSelection(false);
        // Preserve the selection for the worker's own file checks.
        panel.setResolvesAliases(false);
        if folder {
            panel.setPrompt(Some(&NSString::from_str("Save Here")));
        }
        let (asked, answer) = (panel.clone(), Cell::new(Some(answer)));
        // AppKit retains the completion handler until it runs on the main thread.
        let done = RcBlock::new(move |response: NSModalResponse| {
            let url = (response == NSModalResponseOK)
                .then(|| asked.URL())
                .flatten()
                .filter(|url| url.isFileURL());
            if let Some(answer) = answer.take() {
                answer(url.and_then(|url| url.to_file_path()));
            }
        });
        panel.beginWithCompletionHandler(&done);
        true
    }
}

#[cfg(windows)]
mod system {
    #![expect(
        unsafe_code,
        reason = "Call native Windows dialogs with their SDK bindings"
    )]
    use super::Answer;
    use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf, ptr::null};
    use windows_sys::Win32::{
        Foundation::HWND,
        System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree,
            CoUninitialize,
        },
        UI::{
            Controls::Dialogs::{
                GetOpenFileNameW, OFN_DONTADDTORECENT, OFN_EXPLORER, OFN_FILEMUSTEXIST,
                OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_NODEREFERENCELINKS, OFN_PATHMUSTEXIST,
                OPENFILENAMEW,
            },
            Shell::{
                BIF_EDITBOX, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, GPFIDL_DEFAULT,
                SHBrowseForFolderW, SHGetPathFromIDListEx,
            },
        },
    };
    use windows_sys::core::w;

    // Run the modal dialog on its own thread so the worker and both windows
    // can continue to process events. Only the owning window becomes modal.
    pub fn ask(window: &slint::Window, folder: bool, answer: Answer) -> bool {
        let owner = super::owner(window);
        if owner == 0 {
            return false;
        }
        std::thread::Builder::new()
            .spawn(move || answer(open(owner as HWND, folder)))
            .is_ok()
    }

    fn open(owner: HWND, folder: bool) -> Option<PathBuf> {
        let mut path = vec![0u16; 32_768];
        let mode = COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE;
        // SAFETY: Each dialog has a fresh thread. Its owner is a native window
        // handle. All caller buffers remain live for the duration of the call.
        let selected = unsafe {
            if CoInitializeEx(null(), mode as u32) < 0 {
                return None;
            }
            let ok = if folder {
                let mut display = [0u16; 260];
                let info = BROWSEINFOW {
                    hwndOwner: owner,
                    pszDisplayName: display.as_mut_ptr(),
                    lpszTitle: w!("Choose a folder for the download"),
                    ulFlags: BIF_NEWDIALOGSTYLE | BIF_EDITBOX | BIF_RETURNONLYFSDIRS,
                    ..Default::default()
                };
                let item = SHBrowseForFolderW(&info);
                if item.is_null() {
                    false
                } else {
                    let result = SHGetPathFromIDListEx(
                        item,
                        path.as_mut_ptr(),
                        path.len() as u32,
                        GPFIDL_DEFAULT,
                    );
                    CoTaskMemFree(item.cast());
                    result != 0
                }
            } else {
                let mut info = OPENFILENAMEW {
                    lStructSize: size_of::<OPENFILENAMEW>() as u32,
                    hwndOwner: owner,
                    lpstrFile: path.as_mut_ptr(),
                    nMaxFile: path.len() as u32,
                    Flags: OFN_EXPLORER
                        | OFN_FILEMUSTEXIST
                        | OFN_PATHMUSTEXIST
                        | OFN_HIDEREADONLY
                        | OFN_NOCHANGEDIR
                        | OFN_DONTADDTORECENT
                        | OFN_NODEREFERENCELINKS,
                    ..Default::default()
                };
                GetOpenFileNameW(&mut info) != 0
            };
            CoUninitialize();
            ok
        };
        if !selected {
            return None;
        }
        let end = path.iter().position(|&n| n == 0)?;
        let path = PathBuf::from(OsString::from_wide(&path[..end]));
        path.is_absolute().then_some(path)
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod system {
    pub fn ask(_: &slint::Window, _: bool, _: super::Answer) -> bool {
        false
    }
}
