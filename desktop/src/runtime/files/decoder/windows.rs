//! Run one decoder in a capability-free AppContainer. Only the two pipe
//! ends are inheritable. Each decoding session owns its AppContainer profile.
#![expect(
    unsafe_code,
    reason = "Configure and verify the child before sending any bytes"
)]

use super::{clip, deadline};
use crate::picture::{Kind, Picture, read_portrait, request};
use std::io::{self, ErrorKind, Read};
use std::mem::{size_of, size_of_val};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0},
    Security::{
        FreeSid, GetTokenInformation,
        Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile},
        PSID, SECURITY_CAPABILITIES, TOKEN_QUERY, TokenIsAppContainer,
    },
    System::{
        JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOB_OBJECT_LIMIT_PROCESS_TIME,
            JOBOBJECT_BASIC_LIMIT_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, SetInformationJobObject,
        },
        Threading::{
            CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
            GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
            OpenProcessToken, PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
            PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
            PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
            UpdateProcThreadAttribute, WaitForSingleObject,
        },
        WindowsProgramming::PROCESS_CREATION_CHILD_PROCESS_RESTRICTED,
    },
};

fn checked(value: i32) -> io::Result<()> {
    if value == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

// Emulation can require dynamic code, which is prohibited in the decoder.
#[link(name = "kernel32")]
unsafe extern "system" {
    fn IsWow64Process2(process: HANDLE, process_machine: *mut u16, native_machine: *mut u16)
    -> i32;
    fn GetErrorMode() -> u32;
    fn SetErrorMode(mode: u32) -> u32;
}

pub(crate) fn prepare_previews() {
    // Children inherit the mode. Report loader failures to the parent instead
    // of opening a system dialog for an incoming frame.
    const SEM_FAILCRITICALERRORS: u32 = 1;
    // SAFETY: Called once before any threads are started. Preserve other flags.
    unsafe { SetErrorMode(GetErrorMode() | SEM_FAILCRITICALERRORS) };
}

#[derive(Clone, Copy)]
enum Role {
    Picture,
    Thumbnail,
    Playback,
}

impl Role {
    fn name(self, native: u16) -> Option<&'static str> {
        const AMD64: u16 = 0x8664;
        const ARM64: u16 = 0xaa64;
        match (self, native) {
            (Self::Picture, AMD64) => Some("damson-preview.exe"),
            (Self::Picture, ARM64) => Some("damson-preview-arm64.exe"),
            (_, AMD64) => Some("damson-clip.exe"),
            (_, ARM64) => Some("damson-clip-arm64.exe"),
            _ => None,
        }
    }

    fn executable(self) -> Option<&'static Path> {
        static PICTURE: OnceLock<Option<PathBuf>> = OnceLock::new();
        static CLIP: OnceLock<Option<PathBuf>> = OnceLock::new();
        let path = match self {
            Self::Picture => &PICTURE,
            Self::Thumbnail | Self::Playback => &CLIP,
        };
        path.get_or_init(|| {
            let (mut process, mut native) = (0, 0);
            // SAFETY: Both USHORT outputs are valid for this process query.
            if unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) } == 0 {
                return None;
            }
            let path = std::env::current_exe()
                .ok()?
                .with_file_name(self.name(native)?);
            path.is_file().then_some(path)
        })
        .as_deref()
    }

    fn budget(self) -> (i64, usize) {
        match self {
            Self::Picture => (4, 288),
            Self::Thumbnail => (5, 384),
            Self::Playback => (120, 384),
        }
    }
}

pub(crate) fn previews_supported() -> bool {
    Role::Picture.executable().is_some()
}

pub(crate) fn clips_supported() -> bool {
    Role::Thumbnail.executable().is_some()
}

// The last view may still be releasing its child after the worker stops.
// Close admission before draining so no late decoder can create storage.
struct Profiles {
    closing: bool,
    active: usize,
}

static PROFILES: Mutex<Profiles> = Mutex::new(Profiles {
    closing: false,
    active: 0,
});
static DRAINED: Condvar = Condvar::new();

pub(crate) fn finish_previews() {
    if let Ok(mut profiles) = PROFILES.lock() {
        profiles.closing = true;
        drop(DRAINED.wait_timeout_while(profiles, Duration::from_secs(6), |p| p.active != 0));
    }
}

struct Lease;

impl Lease {
    fn acquire() -> io::Result<Self> {
        let mut profiles = PROFILES.lock().map_err(|_| ErrorKind::Other)?;
        if profiles.closing {
            return Err(ErrorKind::Interrupted.into());
        }
        profiles.active += 1;
        Ok(Self)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Ok(mut profiles) = PROFILES.lock() {
            profiles.active -= 1;
            if profiles.active == 0 {
                DRAINED.notify_all();
            }
        }
    }
}

// Delete only a profile created by this request. Release the lease after
// the last child's handles and the SID and profile have been released.
struct Container {
    _lease: Lease,
    name: Vec<u16>,
    sid: PSID,
}

impl Container {
    fn create() -> io::Result<Self> {
        let lease = Lease::acquire()?;
        let nonce = crate::runtime::vault::random::<16>().map_err(|_| ErrorKind::Other)?;
        let id = u128::from_le_bytes(nonce);
        let name: Vec<_> = format!("Damson.Preview.{id:032x}")
            .encode_utf16()
            .chain([0])
            .collect();
        let mut sid = null_mut();
        // SAFETY: All three names are terminated and the empty capability list
        // has count zero. Only success transfers the allocated SID.
        let result = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                windows_sys::w!("Damson picture preview"),
                windows_sys::w!("Temporary image decoder"),
                null(),
                0,
                &mut sid,
            )
        };
        if result != 0 {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let profile = Self {
            name,
            sid,
            _lease: lease,
        };
        if profile.sid.is_null() {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(profile)
    }

    fn remove(&mut self) -> io::Result<()> {
        if self.name.is_empty() {
            return Ok(());
        }
        let name = std::mem::take(&mut self.name);
        // Windows may still be releasing the child after the job closes.
        for retry in 0..=4 {
            if retry > 0 {
                std::thread::sleep(Duration::from_millis(25));
            }
            // SAFETY: Only a newly created profile owns this terminated name.
            if unsafe { DeleteAppContainerProfile(name.as_ptr()) } == 0 {
                return Ok(());
            }
        }
        Err(ErrorKind::PermissionDenied.into())
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        if !self.sid.is_null() {
            // SAFETY: Creation allocated this SID. The child no longer borrows it.
            unsafe { FreeSid(self.sid) };
        }
        let _ = self.remove();
    }
}

fn environment() -> io::Result<Vec<u16>> {
    let local = crate::runtime::win32::local_app_data().ok_or(ErrorKind::NotFound)?;
    let system = crate::runtime::win32::windows_directory().ok_or(ErrorKind::NotFound)?;
    environment_block(&local, &system)
}

fn environment_block(local: &Path, system: &Path) -> io::Result<Vec<u16>> {
    // AppContainer startup resolves its private directories from these paths.
    // Inherit no process variables, including credentials and search paths.
    let temp = local.join("Temp");
    let mut block = Vec::new();
    for (name, dir) in [
        ("LOCALAPPDATA=", local),
        ("SystemRoot=", system),
        ("TEMP=", temp.as_path()),
        ("TMP=", temp.as_path()),
    ] {
        if !dir.is_absolute() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let start = block.len();
        block.extend(name.encode_utf16().chain(dir.as_os_str().encode_wide()));
        if block.len() > 32765 || block[start..].contains(&0) {
            return Err(ErrorKind::InvalidInput.into());
        }
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn job(role: Role) -> io::Result<OwnedHandle> {
    let (seconds, memory_mib) = role.budget();
    let limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
            LimitFlags: JOB_OBJECT_LIMIT_ACTIVE_PROCESS
                | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                | JOB_OBJECT_LIMIT_PROCESS_MEMORY
                | JOB_OBJECT_LIMIT_PROCESS_TIME,
            ActiveProcessLimit: 1,
            PerProcessUserTimeLimit: seconds * 10_000_000, // 100 ns units
            ..Default::default()
        },
        ProcessMemoryLimit: memory_mib * 1024 * 1024,
        ..Default::default()
    };
    // SAFETY: Request a new anonymous, non-inheritable job with default security.
    let raw = unsafe { CreateJobObjectW(null(), null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The returned handle is owned, valid and closed exactly once.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: The class, pointer and length describe the initialized limits above.
    checked(unsafe {
        SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )
    })?;
    Ok(job)
}

struct Attributes<'a> {
    storage: Box<[usize]>,
    values: std::marker::PhantomData<&'a ()>,
}

impl<'a> Attributes<'a> {
    fn new(count: u32) -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: A null first argument requests the required buffer size.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes) };
        if bytes == 0 || bytes > 64 * 1024 {
            return Err(ErrorKind::InvalidData.into());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())].into_boxed_slice();
        // SAFETY: This allocation is pointer-aligned and remains stable through Drop.
        checked(unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), count, 0, &mut bytes)
        })?;
        Ok(Self {
            storage,
            values: std::marker::PhantomData,
        })
    }

    fn raw(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.storage.as_mut_ptr().cast()
    }

    fn add<T>(&mut self, key: u32, value: &'a T) -> io::Result<()> {
        // SAFETY: The fixed attributes below use Win32 representations, with values
        // borrowed until the list is deleted. No previous value is requested.
        checked(unsafe {
            UpdateProcThreadAttribute(
                self.raw(),
                0,
                key as usize,
                (&raw const *value).cast(),
                size_of_val(value),
                null_mut(),
                null(),
            )
        })
    }
}
impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        // SAFETY: Only initialized lists reach Drop, before storage is freed.
        unsafe { DeleteProcThreadAttributeList(self.raw()) };
    }
}

fn verify_container(process: &OwnedHandle) -> io::Result<()> {
    let mut raw = null_mut();
    // SAFETY: The suspended process is alive. Query only its token type.
    checked(unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut raw) })?;
    // SAFETY: Successful OpenProcessToken transfers one new handle.
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut isolated = 0u32;
    let mut written = 0;
    // SAFETY: TokenIsAppContainer writes a DWORD and its actual size.
    checked(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenIsAppContainer,
            (&raw mut isolated).cast(),
            size_of::<u32>() as u32,
            &mut written,
        )
    })?;
    if isolated != 1 || written != size_of::<u32>() as u32 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn start(
    container: &Container,
    role: Role,
    job: &OwnedHandle,
    input: io::PipeReader,
    output: io::PipeWriter,
) -> io::Result<OwnedHandle> {
    let executable = role.executable().ok_or(ErrorKind::NotFound)?;
    let working = executable.parent().ok_or(ErrorKind::InvalidInput)?;
    let directory: Vec<_> = working.as_os_str().encode_wide().chain([0]).collect();
    let path: Vec<_> = executable.as_os_str().encode_wide().chain([0]).collect();
    let capabilities = SECURITY_CAPABILITIES {
        AppContainerSid: container.sid,
        ..Default::default()
    };
    let jobs = [job.as_raw_handle()];
    let handles: [HANDLE; 2] = [input.as_raw_handle(), output.as_raw_handle()];
    // winbase.h process creation policy bits, absent from windows-sys.
    const DISABLE_WIN32K: u64 = 1 << 28;
    const DISABLE_DYNAMIC_CODE: u64 = 1 << 36;
    const DISABLE_REMOTE_IMAGES: u64 = 1 << 52;
    let mitigation = DISABLE_WIN32K | DISABLE_DYNAMIC_CODE | DISABLE_REMOTE_IMAGES;
    let child_policy = PROCESS_CREATION_CHILD_PROCESS_RESTRICTED;
    let mut list = Attributes::new(5)?;
    list.add(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
    list.add(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, &capabilities)?;
    list.add(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
    list.add(PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, &child_policy)?;
    list.add(PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY, &mitigation)?;
    let startup = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: size_of::<STARTUPINFOEXW>() as u32,
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: handles[0],
            hStdOutput: handles[1],
            hStdError: handles[1],
            ..Default::default()
        },
        lpAttributeList: list.raw(),
    };
    let mut info = PROCESS_INFORMATION::default();
    let environment = environment()?;
    // A windowless console can still require a console host during startup.
    // The decoder uses only the explicit pipe handles.
    let flags = EXTENDED_STARTUPINFO_PRESENT
        | CREATE_SUSPENDED
        | DETACHED_PROCESS
        | CREATE_UNICODE_ENVIRONMENT;
    for h in handles {
        // SAFETY: These ends belong exclusively to start and close on all returns.
        checked(unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) })?;
    }
    // SAFETY: The fully qualified application path and directory are terminated,
    // the environment block has two terminators, and all listed handles, structures
    // and attributes stay live through this call. The job applies at creation.
    checked(unsafe {
        CreateProcessW(
            path.as_ptr(),
            null_mut(),
            null(),
            null(),
            1,
            flags,
            environment.as_ptr().cast(),
            directory.as_ptr(),
            &startup.StartupInfo,
            &mut info,
        )
    })?;
    // SAFETY: Successful creation transfers both handles to this caller.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(info.hProcess),
            OwnedHandle::from_raw_handle(info.hThread),
        )
    };
    verify_container(&process)?;
    // SAFETY: Only this caller resumes the freshly created, suspended primary thread.
    if unsafe { ResumeThread(thread.as_raw_handle()) } != 1 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(process)
}

pub(super) fn open_view() -> Option<impl FnMut(&[u8]) -> Option<Picture>> {
    let container = Container::create().ok()?;
    Some(move |bytes: &[u8]| {
        let until = Instant::now() + Duration::from_secs(5);
        exchange(&container, Kind::Screen, bytes, until).ok()
    })
}

fn isolated<T>(run: impl FnOnce(&Container, Instant) -> io::Result<T>) -> io::Result<T> {
    let until = Instant::now() + Duration::from_secs(5);
    let mut container = Container::create()?;
    let result = run(&container, until);
    let cleanup = container.remove();
    let value = result?;
    cleanup?;
    Ok(value)
}

pub(super) fn decode(kind: Kind, data: &[u8]) -> io::Result<Picture> {
    isolated(|container, until| exchange(container, kind, data, until))
}

fn exchange(container: &Container, kind: Kind, data: &[u8], until: Instant) -> io::Result<Picture> {
    child(container, Role::Picture, until, |reader, writer, _| {
        request(writer, kind, data)?;
        Picture::read(reader, kind)
    })
}

pub(super) fn portrait(data: &[u8]) -> io::Result<Vec<u8>> {
    isolated(|container, until| {
        child(container, Role::Picture, until, |reader, writer, _| {
            request(writer, Kind::Portrait, data)?;
            read_portrait(reader)
        })
    })
}

pub(super) fn thumbnail(data: &[u8]) -> io::Result<Picture> {
    isolated(|container, until| {
        child(
            container,
            Role::Thumbnail,
            until,
            |reader, writer, timer| clip::thumbnail(reader, writer, timer, data),
        )
    })
}

pub(super) fn play<T>(
    data: &[u8],
    run: impl FnOnce(&mut dyn clip::Playback) -> io::Result<T>,
) -> io::Result<T> {
    isolated(|container, until| {
        child(container, Role::Playback, until, |reader, writer, timer| {
            clip::play(reader, writer, timer, data, run)
        })
    })
}

fn child<T>(
    container: &Container,
    role: Role,
    until: Instant,
    run: impl FnOnce(&mut io::PipeReader, io::PipeWriter, &mut deadline::Deadline) -> io::Result<T>,
) -> io::Result<T> {
    let (input, writer) = io::pipe()?;
    let (mut reader, output) = io::pipe()?;
    let job = job(role)?;
    // Both child pipe ends must close before a different launch can proceed.
    let process = crate::launch_child(|| start(container, role, &job, input, output))?;
    // The timer owns the only job handle. Closing it terminates the child
    // and releases both pipes, even if the decoder has stopped reading.
    let result = deadline::bounded(
        until,
        move || drop(job),
        |timer| {
            let value = run(&mut reader, writer, timer)?;
            if matches!(role, Role::Playback) {
                // The caller can close a player with up to four frames in flight.
                // Closing the read end releases a decoder blocked on those frames.
                drop(reader);
                return Ok(value);
            }
            if matches!(role, Role::Thumbnail) && reader.read(&mut [0])? != 0 {
                return Err(ErrorKind::InvalidData.into());
            }
            // SAFETY: The timer closes the job on expiry, which ends the wait.
            // The process handle remains valid through the exit code check.
            let mut code = 0;
            unsafe {
                if WaitForSingleObject(process.as_raw_handle(), 5000) != WAIT_OBJECT_0 {
                    return Err(ErrorKind::TimedOut.into());
                }
                checked(GetExitCodeProcess(process.as_raw_handle(), &mut code))?;
            }
            if code != 0 {
                return Err(ErrorKind::InvalidData.into());
            }
            Ok(value)
        },
    );
    // Termination on job close is asynchronous. Wait for the process to
    // release its profile before attempting removal.
    // SAFETY: The handle is owned until this function returns.
    if unsafe { WaitForSingleObject(process.as_raw_handle(), 1000) } != WAIT_OBJECT_0 {
        return Err(ErrorKind::TimedOut.into());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_matches_the_host_instead_of_the_launcher() {
        assert_eq!(Role::Picture.name(0x8664), Some("damson-preview.exe"));
        assert_eq!(Role::Picture.name(0xaa64), Some("damson-preview-arm64.exe"));
        assert_eq!(Role::Picture.name(0), None);
        assert_eq!(Role::Thumbnail.name(0x8664), Some("damson-clip.exe"));
        assert_eq!(Role::Playback.name(0xaa64), Some("damson-clip-arm64.exe"));
        assert_eq!(Role::Playback.name(0), None);
        assert_eq!(Role::Thumbnail.budget(), (5, 384));
        assert_eq!(Role::Playback.budget(), (120, 384));
        assert_eq!(Role::Picture.budget(), (4, 288));
        assert_eq!(Role::Picture.name(0x14c), None);
    }

    #[test]
    fn decoder_gets_only_known_folders() {
        let local = Path::new(r"C:\Local Data");
        let system = Path::new(r"C:\Windows");
        let expected = concat!(
            "LOCALAPPDATA=C:\\Local Data\0",
            "SystemRoot=C:\\Windows\0",
            "TEMP=C:\\Local Data\\Temp\0",
            "TMP=C:\\Local Data\\Temp\0\0"
        );
        assert_eq!(
            environment_block(local, system).unwrap(),
            expected.encode_utf16().collect::<Vec<_>>()
        );
        assert!(environment_block(Path::new("C:\\Local\0EXTRA=value"), system).is_err());
        assert!(environment_block(local, Path::new("relative")).is_err());
        let oversized = format!("C:\\{}", "a".repeat(12_000));
        assert!(environment_block(Path::new(&oversized), system).is_err());
    }
}
