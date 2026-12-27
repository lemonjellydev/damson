//! The Windows picker owns source selection. A separate WinRT apartment
//! holds the capture session and publishes only the latest complete frame.
#![expect(
    unsafe_code,
    reason = "Initialize the window-owned picker and D3D11 device"
)]
use super::{MAX_PICTURE, Samples, Selection};
use ::windows::{
    Foundation::{PropertyType, PropertyValue, TimeSpan, TypedEventHandler},
    Graphics::{
        Capture::{
            Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCapturePicker,
            GraphicsCaptureSession,
        },
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        Imaging::{BitmapEncoder, BitmapPropertySet, BitmapTypedValue, SoftwareBitmap},
        SizeInt32,
    },
    Storage::Streams::{Buffer, DataReader, InMemoryRandomAccessStream, InputStreamOptions},
    Win32::{
        Foundation::{E_FAIL, HMODULE, HWND},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::{D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice},
            Dxgi::IDXGIDevice,
        },
        System::WinRT::{
            Direct3D11::CreateDirect3D11DeviceFromDXGIDevice, RO_INIT_MULTITHREADED, RoInitialize,
            RoUninitialize,
        },
        UI::{Shell::IInitializeWithWindow, WindowsAndMessaging::GetWindowThreadProcessId},
    },
    core::{Error, IInspectable, Interface, Result, h},
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(10);
const FRAME_PERIOD: Duration = Duration::from_millis(167);
const ASYNC_STARTED: i32 = 0;
const WIDTH: u32 = 640;
/// Width and JPEG quality, from the most detail to the smallest result.
const STEPS: [(u32, f32); 6] = [
    (WIDTH, 0.84),
    (WIDTH, 0.63),
    (WIDTH, 0.40),
    (WIDTH, 0.22),
    (WIDTH / 2, 0.40),
    (WIDTH / 2, 0.22),
];

struct State {
    status: Selection,
    viewing: bool,
    generation: u64,
    image: Vec<u8>,
}
struct Shared {
    state: Mutex<State>,
    closed: AtomicBool,
    target: AtomicUsize,
}

impl Shared {
    fn open(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }

    fn generation(&self) -> Option<u64> {
        let state = self.state.lock().ok()?;
        state.viewing.then_some(state.generation)
    }
}

pub(super) struct Capture(Arc<Shared>);

impl Capture {
    pub fn choose(owner: isize, audio: bool) -> Option<Self> {
        if cfg!(test) || owner == 0 || audio {
            return None;
        }
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                status: Selection::Pending,
                viewing: false,
                generation: 0,
                image: vec![],
            }),
            closed: AtomicBool::new(false),
            target: AtomicUsize::new(MAX_PICTURE),
        });
        let worker = shared.clone();
        thread::Builder::new()
            .spawn(move || {
                let result = run(&worker, owner);
                worker.closed.store(true, Ordering::Release);
                if let Ok(mut state) = worker.state.lock() {
                    state.image.clear();
                    state.status = if result.is_err() {
                        Selection::Failed
                    } else {
                        Selection::Canceled
                    };
                }
            })
            .ok()?;
        Some(Self(shared))
    }
    pub fn selection(&self) -> Selection {
        self.0
            .state
            .lock()
            .map_or(Selection::Failed, |state| state.status)
    }
    pub fn watch(&self, value: bool) {
        if let Ok(mut state) = self.0.state.lock() {
            state.generation += 1;
            state.viewing = value;
            state.image.clear();
        }
    }
    /// The following pictures prefer this size over detail.
    pub fn target(&self, bytes: usize) {
        self.0.target.store(bytes, Ordering::Relaxed);
    }
    pub fn picture(&self, dst: &mut [u8]) -> usize {
        let Ok(mut state) = self.0.state.lock() else {
            return 0;
        };
        let n = state.image.len();
        if !self.0.open() || !state.viewing || n > dst.len() {
            return 0;
        }
        dst[..n].copy_from_slice(&state.image);
        state.image.clear();
        n
    }
    pub fn sound(&self) -> Option<Samples> {
        None
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        self.0.closed.store(true, Ordering::Release);
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: Balance the successful initialization on this same thread.
        unsafe { RoUninitialize() };
    }
}

fn fail() -> Error {
    Error::from_hresult(E_FAIL)
}

fn device() -> Result<IDirect3DDevice> {
    let mut device = None;
    // SAFETY: Request the default hardware adapter and a new owned device.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
    }
    let dxgi: IDXGIDevice = device.ok_or_else(fail)?.cast()?;
    // SAFETY: DXGI interface belongs to the device just created in this apartment.
    unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?.cast()
}

fn run(shared: &Arc<Shared>, owner: isize) -> Result<()> {
    // SAFETY: This new thread has no prior COM initialization.
    unsafe { RoInitialize(RO_INIT_MULTITHREADED) }?;
    let _apartment = Apartment;
    if !GraphicsCaptureSession::IsSupported()? {
        return Err(fail());
    }
    let picker = GraphicsCapturePicker::new()?;
    let hwnd = HWND(owner as *mut _);
    let mut pid = 0;
    // SAFETY: Windows checks the borrowed HWND. Bind the picker only to
    // a live window belonging to this process.
    unsafe {
        if GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0 || pid != std::process::id() {
            return Err(fail());
        }
        picker.cast::<IInitializeWithWindow>()?.Initialize(hwnd)?;
    }
    if !shared.open() {
        return Ok(());
    }
    let pick = picker.PickSingleItemAsync()?;
    let until = Instant::now() + Duration::from_secs(120);
    while pick.Status()?.0 == ASYNC_STARTED {
        if !shared.open() || Instant::now() >= until {
            pick.Cancel()?;
            return Ok(());
        }
        thread::sleep(Duration::from_millis(40));
    }
    let Ok(item) = pick.GetResults() else {
        return Ok(());
    };
    let closed = Arc::downgrade(shared);
    let observer = item.Closed(
        &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            if let Some(shared) = closed.upgrade() {
                shared.closed.store(true, Ordering::Release);
            }
            Ok(())
        }),
    )?;
    let result = display(shared, &item);
    item.RemoveClosed(observer)?;
    result
}

fn display(shared: &Shared, item: &GraphicsCaptureItem) -> Result<()> {
    shared.state.lock().map_err(|_| fail())?.status = Selection::Ready;
    while shared.open() {
        let Some(generation) = shared.generation() else {
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        let device = device()?;
        let size = item.Size()?;
        check_size(size)?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;
        let session = pool.CreateCaptureSession(item)?;
        let result = stream(shared, generation, &pool, &session, &device, size);
        let stopped = session.Close();
        pool.Close()?;
        stopped?;
        result?;
    }
    Ok(())
}

fn check_size(size: SizeInt32) -> Result<()> {
    if !(1..=8192).contains(&size.Width)
        || !(1..=8192).contains(&size.Height)
        || size.Width as i64 * size.Height as i64 > 9_216_000
    {
        return Err(fail());
    }
    Ok(())
}

fn stream(
    shared: &Shared,
    generation: u64,
    pool: &Direct3D11CaptureFramePool,
    session: &GraphicsCaptureSession,
    device: &IDirect3DDevice,
    mut size: SizeInt32,
) -> Result<()> {
    let ready = Arc::new(AtomicBool::new(false));
    let event = ready.clone();
    let callback = pool.FrameArrived(&TypedEventHandler::<
        Direct3D11CaptureFramePool,
        IInspectable,
    >::new(move |_, _| {
        event.store(true, Ordering::Release);
        Ok(())
    }))?;
    // Earlier Windows versions lack the OS throttle. Also pace reads locally.
    let _ = session.SetMinUpdateInterval(TimeSpan {
        Duration: 1_670_000,
    });
    session.StartCapture()?;
    let mut next = Instant::now();
    while shared.open() && shared.generation() == Some(generation) {
        if Instant::now() < next || !ready.swap(false, Ordering::AcqRel) {
            thread::sleep(TICK);
            continue;
        }
        next = Instant::now() + FRAME_PERIOD;
        let Ok(frame) = pool.TryGetNextFrame() else {
            continue;
        };
        let content = frame.ContentSize()?;
        // Never encode pixels outside ContentSize, including after a resize.
        if content.Width != size.Width || content.Height != size.Height {
            frame.Close()?;
            check_size(content)?;
            size = content;
            pool.Recreate(device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
            continue;
        }
        let copy = SoftwareBitmap::CreateCopyFromSurfaceAsync(&frame.Surface()?)?;
        let start = Instant::now();
        while copy.Status()?.0 == ASYNC_STARTED {
            if !shared.open()
                || shared.generation() != Some(generation)
                || start.elapsed() > Duration::from_secs(2)
            {
                copy.Cancel()?;
                frame.Close()?;
                return Err(fail());
            }
            thread::sleep(TICK);
        }
        let bitmap = copy.GetResults()?;
        frame.Close()?;
        if bitmap.PixelWidth()? != size.Width || bitmap.PixelHeight()? != size.Height {
            return Err(fail());
        }
        let encoded = encode(&bitmap, size, shared);
        bitmap.Close()?;
        let data = encoded?;
        let mut state = shared.state.lock().map_err(|_| fail())?;
        if state.viewing && state.generation == generation && shared.open() {
            state.image = data;
        }
    }
    pool.RemoveFrameArrived(callback)
}

/// Returns the best quality within the target size, or else the smallest
/// result within the limit.
fn encode(bitmap: &SoftwareBitmap, size: SizeInt32, shared: &Shared) -> Result<Vec<u8>> {
    let target = shared.target.load(Ordering::Relaxed);
    let mut smallest = None;
    for (width, quality) in STEPS {
        // Half the size loses more detail than a low quality.
        if width < WIDTH && smallest.is_some() {
            break;
        }
        if let Some(data) = jpeg(bitmap, size, width, quality, shared)? {
            let done = data.len() <= target;
            smallest = Some(data);
            if done {
                break;
            }
        }
    }
    smallest.ok_or_else(fail)
}

/// Returns None if the result exceeds the limit.
fn jpeg(
    bitmap: &SoftwareBitmap,
    size: SizeInt32,
    width: u32,
    quality: f32,
    shared: &Shared,
) -> Result<Option<Vec<u8>>> {
    let (w, h) = (size.Width as u32, size.Height as u32);
    let stream = InMemoryRandomAccessStream::new()?;
    let options = BitmapPropertySet::new()?;
    options.Insert(
        h!("ImageQuality"),
        &BitmapTypedValue::Create(&PropertyValue::CreateSingle(quality)?, PropertyType::Single)?,
    )?;
    let encoder = BitmapEncoder::CreateWithEncodingOptionsAsync(
        BitmapEncoder::JpegEncoderId()?,
        &stream,
        &options,
    )?
    .join()?;
    encoder.SetSoftwareBitmap(bitmap)?;
    let transform = encoder.BitmapTransform()?;
    let height = width * 3 / 4;
    transform.SetScaledWidth(w.min(width).min((height * w / h).max(1)))?;
    transform.SetScaledHeight(h.min(height).min((width * h / w).max(1)))?;
    let encode = encoder.FlushAsync()?;
    let start = Instant::now();
    while encode.Status()?.0 == ASYNC_STARTED {
        if !shared.open() || start.elapsed() > Duration::from_secs(2) {
            encode.Cancel()?;
            return Err(fail());
        }
        thread::sleep(TICK);
    }
    encode.GetResults()?;
    let len = stream.Size()?;
    if len == 0 || len > MAX_PICTURE as u64 {
        return Ok(None);
    }
    stream.Seek(0)?;
    let input = stream
        .ReadAsync(
            &Buffer::Create(len as u32)?,
            len as u32,
            InputStreamOptions::None,
        )?
        .join()?;
    let mut data = vec![0; len as usize];
    DataReader::FromBuffer(&input)?.ReadBytes(&mut data)?;
    Ok(Some(data))
}
