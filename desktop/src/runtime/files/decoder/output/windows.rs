//! Shared WASAPI output on the default multimedia endpoint. Stream volume
//! affects this clip alone, including audio already submitted to the mixer.
#![expect(
    unsafe_code,
    reason = "WASAPI interfaces stay on their creating thread"
)]
use super::{Device, Sound, invalid};
use std::{io, ptr};
use windows::Win32::{
    Media::Audio::*,
    System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    },
};

const MAX_VOLUME_CHANNELS: usize = 32;
// WASAPI uses 100 ns units. Request 100 ms of headroom for scheduling delays.
const BUFFER_DURATION: i64 = 1_000_000;

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: Each successful CoInitializeEx owns one call on this thread.
        unsafe { CoUninitialize() };
    }
}

pub(super) struct Output {
    stream: IAudioRenderClient,
    volume: IAudioStreamVolume,
    client: IAudioClient,
    capacity: u32,
    channels: usize,
    volume_channels: usize,
    started: bool,
    _apartment: Apartment,
}

impl Output {
    pub fn open(sound: Sound) -> Option<Self> {
        let channels = u16::from(sound.channels);
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: channels,
            nSamplesPerSec: sound.rate,
            nAvgBytesPerSec: sound.rate * u32::from(channels) * 2,
            nBlockAlign: channels * 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        // SAFETY: The device thread owns COM until all interfaces are released.
        // Initialize copies the validated mono or stereo PCM format.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()?;
            let apartment = Apartment;
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let endpoint = devices.GetDefaultAudioEndpoint(eRender, eMultimedia).ok()?;
            let client: IAudioClient = endpoint.Activate(CLSCTX_ALL, None).ok()?;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    BUFFER_DURATION,
                    0,
                    &format,
                    None,
                )
                .ok()?;
            let capacity = client.GetBufferSize().ok()?;
            let volume: IAudioStreamVolume = client.GetService().ok()?;
            // Automatic conversion can expose stereo volume controls for
            // mono PCM. Only the original channel count determines frame size.
            let volume_channels = volume.GetChannelCount().ok()? as usize;
            if capacity == 0
                || capacity > sound.rate
                || !(1..=MAX_VOLUME_CHANNELS).contains(&volume_channels)
            {
                return None;
            }
            Some(Self {
                stream: client.GetService().ok()?,
                volume,
                client,
                capacity,
                channels: usize::from(channels),
                volume_channels,
                started: false,
                _apartment: apartment,
            })
        }
    }
}

impl Device for Output {
    fn silence(&mut self, muted: bool) -> io::Result<()> {
        let levels = [if muted { 0.0 } else { 1.0 }; MAX_VOLUME_CHANNELS];
        // SAFETY: The slice length equals the checked stream channel count.
        unsafe { self.volume.SetAllVolumes(&levels[..self.volume_channels]) }
            .map_err(io::Error::other)
    }

    fn pause(&mut self, paused: bool) -> io::Result<()> {
        // SAFETY: Only the output thread starts and stops this initialized stream.
        unsafe {
            if paused {
                self.client.Stop()
            } else {
                self.client.Start()
            }
        }
        .map_err(io::Error::other)?;
        self.started = !paused;
        Ok(())
    }

    fn pending(&self) -> io::Result<u64> {
        // SAFETY: Shared render padding counts queued frames in the client format.
        unsafe { self.client.GetCurrentPadding() }
            .map(u64::from)
            .map_err(io::Error::other)
    }

    fn write(&mut self, pcm: &[i16]) -> io::Result<usize> {
        let room = u64::from(self.capacity)
            .checked_sub(self.pending()?)
            .ok_or_else(invalid)?;
        let frames = (pcm.len() / self.channels).min(room as usize);
        if frames == 0 {
            return Ok(0);
        }
        let count = frames * self.channels;
        // SAFETY: The requested frames fit both the PCM slice and the free
        // endpoint space. Release the buffer exactly once on this thread.
        unsafe {
            let buffer = self
                .stream
                .GetBuffer(frames as u32)
                .map_err(io::Error::other)?;
            if buffer.is_null() {
                self.stream.ReleaseBuffer(0, 0).map_err(io::Error::other)?;
                return Err(invalid());
            }
            ptr::copy_nonoverlapping(pcm.as_ptr().cast::<u8>(), buffer, count * 2);
            self.stream
                .ReleaseBuffer(frames as u32, 0)
                .map_err(io::Error::other)?;
        }
        Ok(count)
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if self.started {
            let _ = self.pause(true);
        }
    }
}
