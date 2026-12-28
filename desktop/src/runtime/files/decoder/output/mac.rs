//! Output-only Audio Queue. The queue retains native buffers and copies PCM
//! before returning, so callbacks never access Rust memory.
#![expect(unsafe_code, reason = "Audio Queue bridge on the output thread")]
use super::{Device, Sound};
use std::ffi::c_void;
use std::io;

type Handle = *const c_void;

unsafe extern "C" {
    fn damson_clip_open(rate: u32, channels: u32) -> Handle;
    fn damson_clip_mute(handle: Handle, muted: bool) -> bool;
    fn damson_clip_pause(handle: Handle, paused: bool) -> bool;
    fn damson_clip_pending(handle: Handle) -> u32;
    fn damson_clip_write(handle: Handle, pcm: *const i16, count: usize) -> i32;
    fn damson_queue_close(handle: Handle) -> bool;
}

pub(super) struct Output(Handle);

impl Output {
    pub fn open(sound: Sound) -> Option<Self> {
        // SAFETY: Success transfers a retained reference to this thread.
        let q = unsafe { damson_clip_open(sound.rate, u32::from(sound.channels)) };
        if q.is_null() { None } else { Some(Self(q)) }
    }
}

impl Device for Output {
    fn silence(&mut self, muted: bool) -> io::Result<()> {
        // SAFETY: The queue remains live until Drop on the same thread.
        unsafe { damson_clip_mute(self.0, muted) }
            .then_some(())
            .ok_or(io::ErrorKind::Other.into())
    }

    fn pause(&mut self, paused: bool) -> io::Result<()> {
        // SAFETY: No other thread starts or pauses this queue.
        unsafe { damson_clip_pause(self.0, paused) }
            .then_some(())
            .ok_or(io::ErrorKind::Other.into())
    }

    fn pending(&self) -> io::Result<u64> {
        // SAFETY: The native bridge reads the current queue time synchronously.
        Ok(unsafe { damson_clip_pending(self.0) }.into())
    }

    fn write(&mut self, pcm: &[i16]) -> io::Result<usize> {
        // SAFETY: Only pcm.len() initialized 16-bit samples are accessible.
        let n = unsafe { damson_clip_write(self.0, pcm.as_ptr(), pcm.len()) };
        n.try_into().map_err(|_| io::ErrorKind::Other.into())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // SAFETY: Release the sole retained reference exactly once.
        unsafe { damson_queue_close(self.0) };
    }
}
