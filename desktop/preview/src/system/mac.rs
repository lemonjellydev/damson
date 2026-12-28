//! Safe interface to `clip.m`.
#![expect(
    unsafe_code,
    reason = "Pass checked samples to the installed video and audio decoders"
)]
use super::Frame;
use crate::samples;
use std::ffi::c_void;
use std::ops::Range;
use std::ptr::NonNull;

unsafe extern "C" {
    fn damson_video_open(
        sets: *const *const u8,
        sizes: *const usize,
        count: usize,
        width: i32,
        height: i32,
        to_width: i32,
        to_height: i32,
    ) -> *mut c_void;
    fn damson_video_decode(video: *mut c_void, sample: *const u8, len: usize, out: *mut u8) -> i32;
    fn damson_video_close(video: *mut c_void);
    fn damson_sound_open(descriptor: *const u8, len: u32, rate: u32, channels: u32) -> *mut c_void;
    fn damson_sound_decode(
        sound: *mut c_void,
        packet: *const u8,
        len: u32,
        out: *mut i16,
        capacity: u32,
    ) -> i32;
    fn damson_sound_reset(sound: *mut c_void) -> bool;
    fn damson_sound_close(sound: *mut c_void);
}

/// Frames in one AAC packet.
const PACKET: usize = 1024;

pub struct Video {
    raw: NonNull<c_void>,
    size: usize,
}

impl Drop for Video {
    fn drop(&mut self) {
        // SAFETY: `open` returned this decoder, and it is closed only here.
        unsafe { damson_video_close(self.raw.as_ptr()) };
    }
}

impl Video {
    pub fn open(video: &samples::Video, (width, height): (u32, u32)) -> Option<Self> {
        let sets: Vec<_> = video.sequence.iter().chain(&video.picture).collect();
        let pointers: Vec<_> = sets.iter().map(|set| set.as_ptr()).collect();
        let sizes: Vec<_> = sets.iter().map(|set| set.len()).collect();
        // SAFETY: Both lists have `count` entries for slices that outlive the call.
        let raw = unsafe {
            damson_video_open(
                pointers.as_ptr(),
                sizes.as_ptr(),
                sets.len(),
                video.width.into(),
                video.height.into(),
                width.try_into().ok()?,
                height.try_into().ok()?,
            )
        };
        let size = width as usize * height as usize * 4;
        Some(Self {
            raw: NonNull::new(raw)?,
            size,
        })
    }

    /// Each synchronous submission produces at most one frame.
    pub fn next<'a>(
        &mut self,
        wanted: &Range<i64>,
        mut input: impl FnMut() -> Option<(&'a [u8], i64)>,
    ) -> Option<Frame> {
        loop {
            let (sample, at_us) = input()?;
            let wanted = wanted.contains(&at_us);
            let mut out = vec![0; if wanted { self.size } else { 0 }];
            let pixels = if wanted {
                out.as_mut_ptr()
            } else {
                std::ptr::null_mut()
            };
            // SAFETY: The decoder copies the sample. It writes exactly the output size
            // that it was opened with, or nothing through a null pointer. No callback
            // runs after the call returned.
            let result = unsafe {
                damson_video_decode(self.raw.as_ptr(), sample.as_ptr(), sample.len(), pixels)
            };
            match result {
                1 if wanted => return Some((at_us, out)),
                0 if !wanted => continue,
                _ => return None,
            }
        }
    }

    /// Decoding resumes at a key frame with no pending output.
    pub fn reset(&mut self) -> Option<()> {
        Some(())
    }
}

/// ISO/IEC 14496-1 `ES_Descriptor` for AudioConverter. The buffer size
/// and bit rate fields are unspecified.
fn descriptor([first, second]: [u8; 2]) -> [u8; 27] {
    let mut out = [0; 27];
    out[..2].copy_from_slice(&[3, 25]);
    out[5..9].copy_from_slice(&[4, 17, 0x40, 0x15]);
    out[20..].copy_from_slice(&[5, 2, first, second, 6, 1, 2]);
    out
}

pub struct Sound {
    raw: NonNull<c_void>,
    channels: usize,
}

impl Drop for Sound {
    fn drop(&mut self) {
        // SAFETY: `open` returned this decoder, and it is closed only here.
        unsafe { damson_sound_close(self.raw.as_ptr()) };
    }
}

impl Sound {
    pub fn open(sound: &samples::Sound) -> Option<Self> {
        let descriptor = descriptor(sound.config()?);
        // SAFETY: The converter copies the descriptor.
        let raw = unsafe {
            damson_sound_open(
                descriptor.as_ptr(),
                descriptor.len().try_into().ok()?,
                sound.rate,
                sound.channels.into(),
            )
        };
        Some(Self {
            raw: NonNull::new(raw)?,
            channels: sound.channels.into(),
        })
    }

    /// Interleaved frames of one packet and the number of the first one.
    pub fn decode(&mut self, packet: &[u8], first: i64) -> Option<(i64, Vec<i16>)> {
        let mut out = vec![0; PACKET * self.channels];
        let len = packet.len().try_into().ok()?;
        // SAFETY: The converter reads the packet during this call only, and
        // `out` has room for `PACKET` frames.
        let frames = unsafe {
            damson_sound_decode(
                self.raw.as_ptr(),
                packet.as_ptr(),
                len,
                out.as_mut_ptr(),
                PACKET as u32,
            )
        };
        let frames = usize::try_from(frames).ok()?;
        out.truncate(frames * self.channels);
        Some((first, out))
    }

    /// Forget earlier packets before continuing somewhere else.
    pub fn reset(&mut self) -> Option<()> {
        // SAFETY: The decoder is open.
        unsafe { damson_sound_reset(self.raw.as_ptr()) }.then_some(())
    }
}
