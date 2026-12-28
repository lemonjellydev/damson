//! Decode H.264 and AAC samples in memory with Media Foundation transforms.
#![expect(
    unsafe_code,
    reason = "Pass checked samples to the installed video and audio decoders"
)]
use super::Frame;
use crate::nv12::{self, Color, Picture};
use crate::samples;
use std::mem::{self, ManuallyDrop};
use std::ops::Range;
use std::sync::OnceLock;
use std::{ptr, slice};
use windows::Win32::Foundation::{E_POINTER, E_UNEXPECTED};
use windows::Win32::Media::MediaFoundation::{
    CMSAACDecMFT, CMSH264DecoderMFT, IMFMediaType, IMFSample, IMFTransform, MF_E_BUFFERTOOSMALL,
    MF_E_INVALIDMEDIATYPE, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE,
    MF_MT_SUBTYPE, MF_MT_USER_DATA, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF_VERSION,
    MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateAlignedMemoryBuffer, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFMediaType_Video,
    MFNominalRange_0_255, MFSTARTUP_LITE, MFStartup, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_TYPE,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoArea, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFVideoInterlace_MixedInterlaceOrProgressive, MFVideoTransferMatrix_BT601,
    MFVideoTransferMatrix_BT709,
};
use windows::Win32::System::Com::{CLSCTX, CLSCTX_INPROC_SERVER, CoIncrementMTAUsage, MULTI_QI};
use windows::core::{GUID, HRESULT, Interface, Result};

/// Media Foundation counts time in units of 100 ns.
const SECOND: i64 = 10_000_000;
const MICROSECOND: i64 = 10;
/// Shift timestamps by the maximum preroll to keep decoder input nonnegative.
const SHIFT_US: i64 = samples::MAX_LENGTH_US;
/// Rows of a landscape picture. Up to this size it uses the colors of standard
/// definition unless the stream names its own.
const STANDARD_DEFINITION: usize = 576;

/// Prepare COM and Media Foundation for all threads until the process ends.
fn start() -> Result<()> {
    static STARTED: OnceLock<Result<()>> = OnceLock::new();
    // SAFETY: Neither call takes a pointer. `LITE` leaves out the network part.
    let start = || unsafe {
        CoIncrementMTAUsage()?;
        MFStartup(MF_VERSION, MFSTARTUP_LITE)
    };
    STARTED.get_or_init(start).clone()
}

// A static import of CoCreateInstanceFromApp can link against Ole32, which
// fails to initialize under the decoder process policy. Resolve the same
// AppContainer entry point from the already loaded Combase module.
fn transform(class: &GUID) -> Result<IMFTransform> {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::core::{s, w};
    type Create = unsafe extern "system" fn(
        *const GUID,
        *mut std::ffi::c_void,
        CLSCTX,
        *mut std::ffi::c_void,
        u32,
        *mut MULTI_QI,
    ) -> HRESULT;

    // SAFETY: Combase is already imported for CoIncrementMTAUsage. It stays
    // loaded for the life of this process. The signature is from combaseapi.h.
    let create = unsafe {
        let module = GetModuleHandleW(w!("combase.dll"))?;
        let entry = GetProcAddress(module, s!("CoCreateInstanceFromApp")).ok_or(E_UNEXPECTED)?;
        mem::transmute::<unsafe extern "system" fn() -> isize, Create>(entry)
    };
    let mut entry = MULTI_QI {
        pIID: &IMFTransform::IID,
        ..Default::default()
    };
    // SAFETY: COM is initialized on the calling thread. This requests one
    // in-process IMFTransform with no aggregation or server override. The
    // output owns one reference on success and is null on failure.
    let result = unsafe {
        create(
            class,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            ptr::null_mut(),
            1,
            &mut entry,
        )
    };
    let object = ManuallyDrop::into_inner(entry.pItf);
    result.ok()?;
    entry.hr.ok()?;
    let object = object.ok_or(E_POINTER)?;
    // SAFETY: The requested IID determines the type of the returned pointer.
    // Transfer the reference from the generic MULTI_QI field exactly once.
    Ok(unsafe { IMFTransform::from_raw(object.into_raw()) })
}

enum Output {
    Sample(IMFSample),
    /// Choose the output type again.
    Changed,
    /// More input is needed first.
    Empty,
}

/// A system decoder with one input and one output stream.
struct Decoder {
    transform: IMFTransform,
    /// Buffer that the last call left unused.
    spare: Option<IMFSample>,
}

impl Decoder {
    fn open(class: &GUID, input: &IMFMediaType, output: &GUID) -> Result<Self> {
        // SAFETY: `start` prepared COM, and the media type is complete.
        let transform: IMFTransform = unsafe {
            let transform = transform(class)?;
            transform.SetInputType(0, input, 0)?;
            transform
        };
        let mut decoder = Self {
            transform,
            spare: None,
        };
        decoder.choose(output)?;
        decoder.tell(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING)?;
        decoder.tell(MFT_MESSAGE_NOTIFY_START_OF_STREAM)?;
        Ok(decoder)
    }

    /// Set the first offered output type with this subtype.
    fn choose(&mut self, subtype: &GUID) -> Result<()> {
        // The new type can need larger buffers.
        self.spare = None;
        let mut index = 0;
        loop {
            // SAFETY: The transform is open. An error ends the list.
            unsafe {
                let offered = self.transform.GetOutputAvailableType(0, index)?;
                if offered.GetGUID(&MF_MT_SUBTYPE)? == *subtype {
                    return self.transform.SetOutputType(0, &offered, 0);
                }
            }
            index += 1;
        }
    }

    fn output(&self) -> Result<IMFMediaType> {
        // SAFETY: The transform is open.
        unsafe { self.transform.GetOutputCurrentType(0) }
    }

    fn tell(&self, message: MFT_MESSAGE_TYPE) -> Result<()> {
        // SAFETY: None of the messages used here has a parameter.
        unsafe { self.transform.ProcessMessage(message, 0) }
    }

    fn put(&self, bytes: &[u8], time: i64) -> Result<()> {
        let len = u32::try_from(bytes.len())?;
        // SAFETY: The new buffer has room for `len` bytes while it is locked.
        // The decoder keeps its own reference to the sample.
        unsafe {
            let buffer = MFCreateMemoryBuffer(len)?;
            let mut to = ptr::null_mut();
            buffer.Lock(&mut to, None, None)?;
            ptr::copy_nonoverlapping(bytes.as_ptr(), to, bytes.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            self.transform.ProcessInput(0, &sample, 0)
        }
    }

    /// `None` if the decoder allocates the output itself.
    fn buffer(&self) -> Result<Option<IMFSample>> {
        // SAFETY: The transform is open and has an output type.
        let info = unsafe { self.transform.GetOutputStreamInfo(0) }?;
        if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0 {
            return Ok(None);
        }
        // The function expects the number of bytes minus one.
        let alignment = info.cbAlignment.max(16).next_power_of_two() - 1;
        // SAFETY: Both objects are new.
        unsafe {
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateAlignedMemoryBuffer(info.cbSize, alignment)?)?;
            Ok(Some(sample))
        }
    }

    fn take(&mut self) -> Result<Output> {
        let sample = match self.spare.take() {
            None => self.buffer()?,
            spare => spare,
        };
        let mut outputs = [MFT_OUTPUT_DATA_BUFFER {
            pSample: ManuallyDrop::new(sample),
            ..Default::default()
        }];
        let mut status = 0;
        // SAFETY: There is one entry for the only output stream.
        let result = unsafe { self.transform.ProcessOutput(0, &mut outputs, &mut status) };
        let [output] = outputs;
        drop(ManuallyDrop::into_inner(output.pEvents));
        let sample = ManuallyDrop::into_inner(output.pSample);
        match result {
            Ok(()) => Ok(Output::Sample(sample.ok_or(E_POINTER)?)),
            Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                self.spare = sample;
                Ok(Output::Empty)
            }
            Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(Output::Changed),
            Err(error) => Err(error),
        }
    }
}

/// Read the time and the content of a decoded sample.
fn read<T>(sample: &IMFSample, content: impl FnOnce(&[u8]) -> Result<T>) -> Result<T> {
    // SAFETY: The decoder has initialized `len` bytes. They stay in place until
    // the buffer is unlocked after the last use of the slice.
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut bytes, mut len) = (ptr::null_mut(), 0);
        buffer.Lock(&mut bytes, None, Some(&mut len))?;
        let value = if bytes.is_null() {
            Err(E_POINTER.into())
        } else {
            content(slice::from_raw_parts(bytes, len as usize))
        };
        buffer.Unlock()?;
        value
    }
}

fn time(sample: &IMFSample) -> Result<i64> {
    // SAFETY: The call only returns a number.
    unsafe { sample.GetSampleTime() }
}

/// Position and colors of the visible picture in the buffer of the decoder.
#[derive(Clone, Copy)]
struct Layout {
    stride: usize,
    rows: usize,
    left: usize,
    top: usize,
    color: Color,
}

impl Layout {
    fn read(kind: &IMFMediaType, (width, height): (usize, usize)) -> Result<Self> {
        let invalid = || MF_E_INVALIDMEDIATYPE.into();
        // SAFETY: The media type is complete, and the attribute is defined as
        // this structure. It consists of integers, so any content is valid.
        let (size, stride, area, matrix, range) = unsafe {
            let mut area = MFVideoArea::default();
            let bytes = slice::from_raw_parts_mut(
                (&raw mut area).cast::<u8>(),
                mem::size_of::<MFVideoArea>(),
            );
            let area = kind
                .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None)
                .is_ok()
                .then_some(area);
            (
                kind.GetUINT64(&MF_MT_FRAME_SIZE)?,
                kind.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok(),
                area,
                kind.GetUINT32(&MF_MT_YUV_MATRIX).unwrap_or_default() as i32,
                kind.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE)
                    .unwrap_or_default() as i32,
            )
        };
        let (columns, rows) = ((size >> 32) as usize, size as u32 as usize);
        // A signed number. Negative ones describe pictures from bottom to top.
        let stride = stride.map_or(Some(columns), |n| usize::try_from(n as i32).ok());
        let stride = stride.filter(|n| *n >= columns).ok_or_else(invalid)?;
        let (mut left, mut top) = (0, 0);
        if let Some(area) = area {
            if (area.Area.cx, area.Area.cy) != (width as i32, height as i32) {
                return Err(invalid());
            }
            left = usize::try_from(area.OffsetX.value)?;
            top = usize::try_from(area.OffsetY.value)?;
        }
        if left + width > columns || top + height > rows {
            return Err(invalid());
        }
        let standard = if matrix == MFVideoTransferMatrix_BT601.0 {
            Color::BT601
        } else if matrix == MFVideoTransferMatrix_BT709.0 || width.min(height) > STANDARD_DEFINITION
        {
            Color::BT709
        } else {
            Color::BT601
        };
        Ok(Self {
            stride,
            rows,
            left,
            top,
            color: Color::new(standard, range == MFNominalRange_0_255.0),
        })
    }

    fn rgba(self, bytes: &[u8], shown: (usize, usize), size: (usize, usize)) -> Option<Vec<u8>> {
        let (luma, chroma) = bytes.split_at_checked(self.stride * self.rows)?;
        // One pair of color values covers two rows and two columns.
        let picture = Picture {
            luma: luma.get(self.top * self.stride + self.left..)?,
            chroma: chroma.get(self.top / 2 * self.stride + self.left / 2 * 2..)?,
            stride: self.stride,
            size: shown,
        };
        nv12::rgba(&picture, size, self.color)
    }
}

#[derive(PartialEq, Eq)]
enum State {
    Input,
    Output,
    Draining,
    Done,
}

pub struct Video {
    state: State,
    decoder: Decoder,
    /// Parameter sets with start codes.
    sets: Vec<u8>,
    /// The next sample needs them in front of it.
    begin: bool,
    shown: (usize, usize),
    size: (usize, usize),
    /// Unknown until the first frame after a format change.
    layout: Option<Layout>,
}

impl Video {
    pub fn open(video: &samples::Video, size: (u32, u32)) -> Option<Self> {
        Self::try_open(video, size).ok()
    }

    fn try_open(video: &samples::Video, (width, height): (u32, u32)) -> Result<Self> {
        start()?;
        let size = u64::from(video.width) << 32 | u64::from(video.height);
        let interlace = MFVideoInterlace_MixedInterlaceOrProgressive.0 as u32;
        // SAFETY: The media type is new, and it copies each value.
        let input = unsafe {
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, interlace)?;
            input
        };
        let sets = video.sequence.iter().chain(&video.picture);
        Ok(Self {
            state: State::Input,
            decoder: Decoder::open(&CMSH264DecoderMFT, &input, &MFVideoFormat_NV12)?,
            sets: sets
                .flat_map(|set| [&samples::START, &set[..]].concat())
                .collect(),
            begin: true,
            shown: (video.width.into(), video.height.into()),
            size: (width as usize, height as usize),
            layout: None,
        })
    }

    /// A drain can return a whole group of pictures. Keep unread pictures
    /// in the transform and materialize at most one requested frame at a time.
    pub fn next<'a>(
        &mut self,
        wanted: &Range<i64>,
        input: impl FnMut() -> Option<(&'a [u8], i64)>,
    ) -> Option<Frame> {
        self.try_next(wanted, input).ok().flatten()
    }

    fn try_next<'a>(
        &mut self,
        wanted: &Range<i64>,
        mut input: impl FnMut() -> Option<(&'a [u8], i64)>,
    ) -> Result<Option<Frame>> {
        loop {
            match self.state {
                State::Input => {
                    if let Some((sample, at_us)) = input() {
                        self.submit(sample, at_us)?;
                        self.state = State::Output;
                    } else {
                        self.decoder.tell(MFT_MESSAGE_NOTIFY_END_OF_STREAM)?;
                        self.decoder.tell(MFT_MESSAGE_COMMAND_DRAIN)?;
                        self.state = State::Draining;
                    }
                }
                State::Output | State::Draining => {
                    if let Some(frame) = self.frame(wanted)? {
                        return Ok(Some(frame));
                    }
                    self.state = if self.state == State::Draining {
                        State::Done
                    } else {
                        State::Input
                    };
                }
                State::Done => return Ok(None),
            }
        }
    }

    fn submit(&mut self, sample: &[u8], at_us: i64) -> Result<()> {
        let mut bytes = if mem::take(&mut self.begin) {
            self.sets.clone()
        } else {
            Vec::new()
        };
        bytes.extend(samples::start_codes(sample));
        self.decoder.put(&bytes, (at_us + SHIFT_US) * MICROSECOND)
    }

    /// Forget all frames before continuing at a key frame.
    pub fn reset(&mut self) -> Option<()> {
        self.begin = true;
        self.state = State::Input;
        self.decoder.tell(MFT_MESSAGE_COMMAND_FLUSH).ok()?;
        self.decoder.tell(MFT_MESSAGE_NOTIFY_START_OF_STREAM).ok()
    }

    fn frame(&mut self, wanted: &Range<i64>) -> Result<Option<Frame>> {
        loop {
            let sample = match self.decoder.take()? {
                Output::Sample(sample) => sample,
                Output::Changed => {
                    self.decoder.choose(&MFVideoFormat_NV12)?;
                    self.layout = None;
                    continue;
                }
                Output::Empty => return Ok(None),
            };
            let at_us = time(&sample)? / MICROSECOND - SHIFT_US;
            if !wanted.contains(&at_us) {
                continue;
            }
            let layout = match self.layout {
                Some(layout) => layout,
                None => Layout::read(&self.decoder.output()?, self.shown)?,
            };
            self.layout = Some(layout);
            let pixels = read(&sample, |bytes| {
                let pixels = layout.rgba(bytes, self.shown, self.size);
                pixels.ok_or(MF_E_BUFFERTOOSMALL.into())
            })?;
            return Ok(Some((at_us, pixels)));
        }
    }
}

pub struct Sound {
    decoder: Decoder,
    rate: u32,
    channels: u8,
}

impl Sound {
    pub fn open(sound: &samples::Sound) -> Option<Self> {
        Self::try_open(sound).ok()
    }

    fn try_open(sound: &samples::Sound) -> Result<Self> {
        start()?;
        let config = sound.config().ok_or(MF_E_INVALIDMEDIATYPE)?;
        // Unknown profile and level, for raw packets. The first 12 bytes are the
        // end of HEAACWAVEINFO.
        const UNKNOWN: u8 = 0xfe;
        let mut data = [0; 14];
        data[2] = UNKNOWN;
        data[12..].copy_from_slice(&config);
        // SAFETY: The media type is new, and it copies each value.
        let input = unsafe {
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sound.rate)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, sound.channels.into())?;
            input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, i16::BITS)?;
            input.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            input.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, UNKNOWN.into())?;
            input.SetBlob(&MF_MT_USER_DATA, &data)?;
            input
        };
        let sound = Self {
            decoder: Decoder::open(&CMSAACDecMFT, &input, &MFAudioFormat_PCM)?,
            rate: sound.rate,
            channels: sound.channels,
        };
        sound.check()?;
        Ok(sound)
    }

    /// The app was told this format before the first packet.
    fn check(&self) -> Result<()> {
        let output = self.decoder.output()?;
        for (key, expected) in [
            (MF_MT_AUDIO_SAMPLES_PER_SECOND, self.rate),
            (MF_MT_AUDIO_NUM_CHANNELS, self.channels.into()),
            (MF_MT_AUDIO_BITS_PER_SAMPLE, i16::BITS),
        ] {
            // SAFETY: The media type is complete.
            if unsafe { output.GetUINT32(&key) }? != expected {
                return Err(MF_E_INVALIDMEDIATYPE.into());
            }
        }
        Ok(())
    }

    /// Interleaved frames that are complete and the number of the first one.
    /// They can belong to an earlier packet.
    pub fn decode(&mut self, packet: &[u8], first: i64) -> Option<(i64, Vec<i16>)> {
        self.try_decode(packet, first).ok()
    }

    fn try_decode(&mut self, packet: &[u8], mut first: i64) -> Result<(i64, Vec<i16>)> {
        let rate = i64::from(self.rate);
        let shift = rate * (SHIFT_US * MICROSECOND / SECOND);
        self.decoder.put(packet, (first + shift) * SECOND / rate)?;
        let mut out = Vec::new();
        loop {
            let sample = match self.decoder.take()? {
                Output::Sample(sample) => sample,
                Output::Changed => {
                    self.decoder.choose(&MFAudioFormat_PCM)?;
                    self.check()?;
                    continue;
                }
                Output::Empty => return Ok((first, out)),
            };
            if out.is_empty() {
                first = (time(&sample)? * rate + SECOND / 2).div_euclid(SECOND) - shift;
            }
            read(&sample, |bytes| {
                let (values, rest) = bytes.as_chunks();
                if !rest.is_empty() || values.len() % usize::from(self.channels) != 0 {
                    return Err(E_UNEXPECTED.into());
                }
                out.extend(values.iter().copied().map(i16::from_le_bytes));
                Ok(())
            })?;
        }
    }

    /// Forget earlier packets before continuing somewhere else.
    pub fn reset(&mut self) -> Option<()> {
        self.decoder.tell(MFT_MESSAGE_COMMAND_FLUSH).ok()?;
        self.decoder.tell(MFT_MESSAGE_NOTIFY_START_OF_STREAM).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container;

    const CLIP: &[u8] = include_bytes!("../../tests/clip.mp4");

    // The results contain the error code of the system, unlike those of `open`.
    #[test]
    fn every_frame_returns_with_the_time_of_its_sample() {
        let video = container::read(CLIP).unwrap().video;
        let mut decoder = Video::try_open(&video, (32, 24)).unwrap();
        let mut expected: Vec<_> = video.samples.iter().map(|s| s.at_us).collect();
        expected.sort_unstable();
        for _ in 0..2 {
            let mut frames = Vec::new();
            let mut input = video
                .samples
                .iter()
                .map(|sample| (&CLIP[sample.bytes.clone()], sample.at_us));
            while let Some(frame) = decoder.try_next(&(0..i64::MAX), || input.next()).unwrap() {
                frames.push(frame);
                assert!(frames.len() <= expected.len());
            }
            assert!(input.next().is_none());
            let times: Vec<_> = frames.iter().map(|(at_us, _)| *at_us).collect();
            assert_eq!(times, expected);
            assert!(frames.iter().all(|(_, pixels)| pixels.len() == 32 * 24 * 4));
            decoder.reset().unwrap();
        }
    }

    #[test]
    fn sound_continues_without_gaps() {
        let sound = container::read(CLIP).unwrap().sound.unwrap();
        let mut decoder = Sound::try_open(&sound).unwrap();
        // Packets before the start have negative numbers.
        for from in [-2112, 48_000] {
            let mut end = None;
            for (n, sample) in sound.samples.iter().enumerate() {
                let first = from + n as i64 * 1024;
                let packet = &CLIP[sample.bytes.clone()];
                let (start, values) = decoder.try_decode(packet, first).unwrap();
                println!("packet at {first}: {} values at {start}", values.len());
                if !values.is_empty() {
                    assert_eq!(start, end.unwrap_or(start));
                    end = Some(start + values.len() as i64 / i64::from(sound.channels));
                }
            }
            assert!(end.is_some());
            decoder.reset().unwrap();
        }
    }
}
