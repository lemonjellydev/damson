//! Play one clip on the inherited pipes. macOS uses the XPC service instead.
#![deny(unsafe_code)]
#[cfg(windows)]
mod clip;
#[cfg(windows)]
mod container;
#[cfg(windows)]
mod nv12;
#[cfg(windows)]
mod preflight;
#[cfg(windows)]
mod samples;
#[cfg(windows)]
mod system;

use std::process::ExitCode;

#[cfg(not(windows))]
fn main() -> ExitCode {
    ExitCode::FAILURE
}

#[cfg(windows)]
fn main() -> ExitCode {
    // The app enforces the deadline of each order and ends this process.
    match clip::serve(std::io::stdin().lock(), std::io::stdout().lock(), |_| ()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
