//! XPC service for macOS picture previews and clips.
#[cfg(target_os = "macos")]
mod budget;
#[cfg(target_os = "macos")]
mod clip;
#[cfg(target_os = "macos")]
mod codec;
#[cfg(target_os = "macos")]
mod container;
// Only the Windows decoder uses it, but its tests need no Windows.
#[cfg(all(target_os = "macos", test))]
mod nv12;
#[cfg(target_os = "macos")]
mod portrait;
#[cfg(target_os = "macos")]
mod preflight;
#[cfg(target_os = "macos")]
mod samples;
#[cfg(target_os = "macos")]
mod system;

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::FAILURE
}

#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "Accept a fresh socket from the native XPC handler"
)]
fn main() {
    use std::{
        io::Write,
        net::Shutdown,
        os::{fd::FromRawFd, unix::net::UnixStream},
    };

    unsafe extern "C" {
        fn damson_preview_named(wanted: *const std::ffi::c_char) -> bool;
        fn damson_preview_busy(working: bool);
        fn damson_preview_service(run: extern "C" fn(i32), cpu_seconds: u32, slots: u32) -> !;
    }
    fn serve(fd: i32, work: impl FnOnce(&UnixStream)) {
        // SAFETY: The XPC handler transfers a new descriptor and never reuses it.
        let mut channel = unsafe { UnixStream::from_raw_fd(fd) };
        if channel.write_all(b"DMS1").is_ok() {
            work(&channel);
        }
        let _ = channel.shutdown(Shutdown::Write);
    }
    extern "C" fn preview(fd: i32) {
        serve(fd, |channel| {
            let _ = codec::run(channel, channel);
        });
    }
    extern "C" fn play(fd: i32) {
        // SAFETY: The function only sets the alarm of this process.
        let busy = |working| unsafe { damson_preview_busy(working) };
        serve(fd, |channel| {
            let _ = clip::serve(channel, channel, busy);
        });
    }
    // SAFETY: The names end with a zero byte, and the function pointers remain
    // valid until process exit.
    unsafe {
        if damson_preview_named(c"org.damson.ClipPlayer".as_ptr()) {
            // The next clip can connect while the previous one closes.
            damson_preview_service(play, 120, 2)
        } else if damson_preview_named(c"org.damson.ClipPreview".as_ptr()) {
            // Isolate poster requests from paused playback sessions.
            damson_preview_service(play, 5, 2)
        } else {
            // One automatic receipt, one stored preview, one watched screen and
            // one profile picture.
            damson_preview_service(preview, 5, 4)
        }
    }
}
