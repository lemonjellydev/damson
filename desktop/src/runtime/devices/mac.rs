//! macOS queue lifetime is confined to the device thread.
#![expect(unsafe_code, reason = "Calls to the Audio Queue bridge")]
use super::{Backend, Device, Feed, Stream};
use std::ffi::c_void;

type Handle = *const c_void;
unsafe extern "C" {
    fn damson_mic_permission(request: bool) -> i32;
    fn damson_queue_open(capture: bool, out: *mut Handle) -> i32;
    fn damson_queue_start(handle: Handle) -> bool;
    fn damson_queue_take(handle: Handle, samples: *mut i16, capacity: usize) -> i32;
    fn damson_queue_return(handle: Handle, samples: *const i16, count: usize) -> bool;
    fn damson_queue_close(handle: Handle) -> bool;
}

pub(super) struct System;
pub(super) struct Queue(Option<Handle>);

impl Backend for System {
    type Stream = Queue;
    fn permission(&mut self, request: bool) -> Result<(), Device> {
        if cfg!(test) {
            return Err(Device::Missing);
        }

        // SAFETY: The asynchronous system prompt retains no Rust references.
        match unsafe { damson_mic_permission(request) } {
            0 => Ok(()),
            1 => Err(Device::Asking),
            2 => Err(Device::Denied),
            3 => Err(Device::Restricted),
            _ => Err(Device::Missing),
        }
    }
    fn open(&mut self, capture: bool) -> Result<Queue, Device> {
        if cfg!(test) {
            return Err(Device::Missing);
        }

        let mut handle = std::ptr::null();
        // SAFETY: A successful open transfers ownership of the reference until close.
        match unsafe { damson_queue_open(capture, &mut handle) } {
            0 if !handle.is_null() => Ok(Queue(Some(handle))),
            2 => Err(Device::Stuck),
            _ => Err(Device::Missing),
        }
    }
}

impl Queue {
    fn shutdown(&mut self) -> Result<(), Device> {
        if let Some(handle) = self.0.take() {
            // SAFETY: Sole owner. No queue callbacks point into Rust.
            if !unsafe { damson_queue_close(handle) } {
                return Err(Device::Stuck);
            }
        }
        Ok(())
    }
}
impl Drop for Queue {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}
impl Stream for Queue {
    fn start(&mut self) -> Result<(), Device> {
        let handle = self.0.ok_or(Device::Off)?;
        // SAFETY: Only the owning thread calls this on an open queue.
        unsafe { damson_queue_start(handle) }
            .then_some(())
            .ok_or(Device::Missing)
    }
    fn step(&mut self, feed: &mut Feed) -> Result<bool, Device> {
        let handle = self.0.ok_or(Device::Off)?;
        let mut samples = [0i16; 160];
        // SAFETY: Both bridge calls borrow the bounded slice synchronously.
        let n = unsafe { damson_queue_take(handle, samples.as_mut_ptr(), samples.len()) };
        if n == 0 {
            return Ok(false);
        }
        let data = samples.get_mut(..n as usize).ok_or(Device::Missing)?;
        let ready = feed.process(data)?;
        if !unsafe { damson_queue_return(handle, data.as_ptr(), data.len()) } {
            return Err(Device::Missing);
        }
        Ok(ready)
    }
    fn close(mut self) -> Result<(), Device> {
        self.shutdown()
    }
}
