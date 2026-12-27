//! Single-channel XPC service for macOS picture decoding.
#[cfg(target_os = "macos")]
mod budget;
#[cfg(target_os = "macos")]
mod codec;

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
    unsafe extern "C" {
        fn damson_preview_service(decode: extern "C" fn(i32)) -> !;
    }
    extern "C" fn run(fd: i32) {
        use std::{
            io::Write,
            net::Shutdown,
            os::{fd::FromRawFd, unix::net::UnixStream},
        };
        // SAFETY: The XPC handler transfers a new descriptor and never reuses it.
        let mut channel = unsafe { UnixStream::from_raw_fd(fd) };
        if channel.write_all(b"DMS1").is_ok() {
            let _ = codec::run(&channel, &channel);
        }
        let _ = channel.shutdown(Shutdown::Write);
    }
    // SAFETY: The function pointer remains valid until process exit.
    unsafe { damson_preview_service(run) }
}
