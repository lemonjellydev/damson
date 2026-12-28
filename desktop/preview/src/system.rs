//! Decode validated samples in memory. A request returns at most one frame
//! because a decoder can buffer several samples before emitting output.
#[cfg(target_os = "macos")]
mod mac;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
pub use mac::{Sound, Video};
#[cfg(windows)]
pub use windows::{Sound, Video};

/// Presentation time in microseconds and opaque RGBA pixels.
pub type Frame = (i64, Vec<u8>);
