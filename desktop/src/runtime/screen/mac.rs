//! The profile worker owns a single picker and closes it on every call exit.
#![expect(
    unsafe_code,
    reason = "Use ScreenCaptureKit through the native picker bridge"
)]
use super::{MAX_PICTURE, Samples, Selection};
use std::ffi::c_void;
use std::ptr::NonNull;

unsafe extern "C" {
    fn damson_pick_screen(sound: i32, limit: usize) -> *mut c_void;
    fn damson_screen_status(handle: *mut c_void) -> i32;
    fn damson_screen_watch(handle: *mut c_void, watch: i32);
    fn damson_screen_target(handle: *mut c_void, bytes: usize);
    fn damson_screen_image(handle: *mut c_void, bytes: *mut u8, capacity: usize) -> usize;
    fn damson_screen_audio(handle: *mut c_void, samples: *mut i16) -> i32;
    fn damson_stop_screen(handle: *mut c_void);
}

pub(super) struct Capture(NonNull<c_void>);
impl Capture {
    pub fn choose(_: isize, sound: bool) -> Option<Self> {
        if cfg!(test) {
            return None;
        }
        // SAFETY: The picker takes only scalar options and returns one retained object.
        NonNull::new(unsafe { damson_pick_screen(sound.into(), MAX_PICTURE) }).map(Self)
    }
    pub fn selection(&self) -> Selection {
        // SAFETY: The object remains retained until Drop.
        match unsafe { damson_screen_status(self.0.as_ptr()) } {
            0 => Selection::Pending,
            1 => Selection::Ready,
            2 => Selection::Canceled,
            _ => Selection::Failed,
        }
    }
    pub fn watch(&self, watching: bool) {
        // SAFETY: The bridge retains the object across the main queue dispatch.
        unsafe { damson_screen_watch(self.0.as_ptr(), watching.into()) }
    }
    /// The following pictures prefer this size over detail.
    pub fn target(&self, bytes: usize) {
        // SAFETY: The object remains retained until Drop and takes only a number.
        unsafe { damson_screen_target(self.0.as_ptr(), bytes) }
    }
    pub fn picture(&self, buffer: &mut [u8]) -> usize {
        // SAFETY: The bridge copies at most the supplied capacity during this call.
        unsafe { damson_screen_image(self.0.as_ptr(), buffer.as_mut_ptr(), buffer.len()) }
    }
    pub fn sound(&self) -> Option<Samples> {
        let mut block = [0; 320];
        // SAFETY: The bridge writes one 20 ms mono block at 16 kHz, exactly 320 samples.
        let ready = unsafe { damson_screen_audio(self.0.as_ptr(), block.as_mut_ptr()) };
        (ready != 0).then(|| Box::new(block))
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: Transfer the last Rust-owned reference exactly once.
        unsafe { damson_stop_screen(self.0.as_ptr()) }
    }
}
