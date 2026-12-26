//! WASAPI shared-mode streams. The owner thread enters COM, opens one
//! communications endpoint, uses its buffers, and releases it before leaving COM.
#![expect(unsafe_code, reason = "WASAPI and COM calls on the owning thread")]
use super::{Backend, Device, Feed, Stream};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            E_ACCESSDENIED, ERROR_ACCESS_DISABLED_BY_POLICY, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Media::Audio::*,
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
                CoUninitialize,
            },
            Threading::{CreateEventW, WaitForSingleObject},
        },
    },
    core::{Error, PCWSTR},
};

pub(super) struct System;
struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: Each successful initialization is balanced on this thread.
        unsafe { CoUninitialize() }
    }
}
enum Service {
    Capture(IAudioCaptureClient),
    Render(IAudioRenderClient),
}

pub(super) struct Endpoint {
    // Drop services before the client and the COM apartment last.
    service: Service,
    client: IAudioClient,
    devices: IMMDeviceEnumerator,
    event: OwnedHandle,
    frames: u32,
    id: Vec<u16>,
    check: Instant,
    started: bool,
    _apartment: Apartment,
}

fn problem(error: Error) -> Device {
    if error.code() == ERROR_ACCESS_DISABLED_BY_POLICY.to_hresult() {
        Device::Restricted
    } else if error.code() == E_ACCESSDENIED {
        Device::Denied
    } else {
        Device::Missing
    }
}

fn default_device(
    devices: &IMMDeviceEnumerator,
    capture: bool,
) -> Result<(IMMDevice, Vec<u16>), Device> {
    let flow = if capture { eCapture } else { eRender };
    // SAFETY: The endpoint ID is a COM-allocated, terminated wide string.
    // Copy it before releasing it. It stays in memory on this thread.
    unsafe {
        let device = devices
            .GetDefaultAudioEndpoint(flow, eCommunications)
            .map_err(problem)?;
        let name = device.GetId().map_err(problem)?;
        if name.is_null() {
            return Err(Device::Missing);
        }
        let id = name.as_wide().to_vec();
        CoTaskMemFree(Some(name.as_ptr().cast()));
        Ok((device, id))
    }
}

impl Backend for System {
    type Stream = Endpoint;
    fn permission(&mut self, _request: bool) -> Result<(), Device> {
        if cfg!(test) {
            return Err(Device::Missing);
        }

        // The endpoint reports denied access on activation or use.
        Ok(())
    }
    fn open(&mut self, capture: bool) -> Result<Endpoint, Device> {
        if cfg!(test) {
            return Err(Device::Missing);
        }

        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 1,
            nSamplesPerSec: 16000,
            nAvgBytesPerSec: 32000,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // SAFETY: COM is initialized on this device thread. The OS copies
        // the format and the event handle outlives the audio client.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(problem)?;
            let apartment = Apartment;
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(problem)?;
            let (device, id) = default_device(&devices, capture)?;
            let raw = CreateEventW(None, false, false, PCWSTR::null()).map_err(problem)?;
            let event = OwnedHandle::from_raw_handle(raw.0);
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(problem)?;
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &format, None)
                .map_err(problem)?;
            client.SetEventHandle(raw).map_err(problem)?;
            let frames = client.GetBufferSize().map_err(problem)?;
            if frames == 0 || frames as usize > MAX_FRAMES {
                return Err(Device::Missing);
            }
            let service = if capture {
                Service::Capture(client.GetService().map_err(problem)?)
            } else {
                let output: IAudioRenderClient = client.GetService().map_err(problem)?;
                output.GetBuffer(frames).map_err(problem)?;
                output
                    .ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                    .map_err(problem)?;
                Service::Render(output)
            };
            Ok(Endpoint {
                service,
                client,
                devices,
                event,
                frames,
                id,
                check: Instant::now() + Duration::from_secs(1),
                started: false,
                _apartment: apartment,
            })
        }
    }
}

// Bound one shared-mode buffer to a quarter second at the requested rate.
const MAX_FRAMES: usize = 4000;
fn input(stream: &IAudioCaptureClient, feed: &mut Feed) -> Result<bool, Device> {
    let (mut data, mut count, mut flags) = (ptr::null_mut(), 0, 0);
    // SAFETY: Copy the entire bounded mono packet before release. Windows
    // can signal silence without data, or success with zero frames.
    let mut samples = [0i16; MAX_FRAMES];
    unsafe {
        if stream.GetNextPacketSize().map_err(problem)? == 0 {
            return Ok(false);
        }
        stream
            .GetBuffer(&mut data, &mut count, &mut flags, None, None)
            .map_err(problem)?;
        if count == 0 {
            return Ok(false);
        }
        let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
        if count as usize > samples.len() || (!silent && data.is_null()) {
            stream.ReleaseBuffer(count).map_err(problem)?;
            return Err(Device::Missing);
        }
        if !silent {
            ptr::copy_nonoverlapping(data, samples.as_mut_ptr().cast(), count as usize * 2);
        }
        stream.ReleaseBuffer(count).map_err(problem)?;
    }
    feed.process(&mut samples[..count as usize])
}

impl Stream for Endpoint {
    fn start(&mut self) -> Result<(), Device> {
        // SAFETY: A valid, initialized client, started exactly once.
        unsafe { self.client.Start().map_err(problem)? };
        self.started = true;
        Ok(())
    }
    fn step(&mut self, feed: &mut Feed) -> Result<bool, Device> {
        let capture = matches!(self.service, Service::Capture(_));
        if Instant::now() >= self.check {
            if default_device(&self.devices, capture)?.1 != self.id {
                return Err(Device::Opening);
            }
            self.check = Instant::now() + Duration::from_secs(1);
        }
        // SAFETY: The owning thread retains the event until after the client.
        match unsafe { WaitForSingleObject(HANDLE(self.event.as_raw_handle()), 10) } {
            WAIT_TIMEOUT => return Ok(false),
            WAIT_OBJECT_0 => {}
            _ => return Err(Device::Missing),
        }
        match &self.service {
            Service::Capture(stream) => {
                let mut heard = false;
                // One event can represent multiple packets. Drain the
                // current batch without starving stop or permission checks.
                for _ in 0..16 {
                    if !input(stream, feed)? {
                        break;
                    }
                    heard = true;
                }
                Ok(heard)
            }
            Service::Render(stream) => {
                // SAFETY: An initialized shared stream reports padding in
                // frames. Write only available frames, exactly two bytes each.
                let used = unsafe { self.client.GetCurrentPadding() }.map_err(problem)?;
                let n = self.frames.checked_sub(used).ok_or(Device::Missing)?;
                if n == 0 {
                    return Ok(false);
                }
                let mut samples = [0i16; MAX_FRAMES];
                let ready = feed.process(&mut samples[..n as usize])?;
                unsafe {
                    let data = stream.GetBuffer(n).map_err(problem)?;
                    if data.is_null() {
                        stream
                            .ReleaseBuffer(n, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                            .map_err(problem)?;
                        return Err(Device::Missing);
                    }
                    ptr::copy_nonoverlapping(samples.as_ptr().cast::<u8>(), data, n as usize * 2);
                    stream.ReleaseBuffer(n, 0).map_err(problem)?;
                }
                Ok(ready)
            }
        }
    }
    fn close(self) -> Result<(), Device> {
        if self.started {
            // SAFETY: Stop and release on the creating thread. Invalidation
            // disconnects an endpoint, which may then be reopened.
            if let Err(e) = unsafe { self.client.Stop() }
                && e.code() != AUDCLNT_E_DEVICE_INVALIDATED
            {
                return Err(Device::Stuck);
            }
        }
        Ok(())
    }
}
