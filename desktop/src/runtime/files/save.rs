//! Publish a marked file only after checking its full contents. During transfer
//! macOS keeps the payload in an unlinked file and Windows marks the open file
//! for deletion on close. Publication never replaces an existing name.
//! Use an ordinary local folder under the user's control. Identity checks
//! cannot prevent another process changing a path between a check and unlink.
use aws_lc_rs::digest::{Context, SHA256};
use damson_core::file::FileName;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

/// Local save failures. Never include a path or file contents in the reported error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// The destination cannot support safe publication. Allow a different directory.
    Folder,
    /// The OS denied write access.
    Denied,
    Full,
    /// The received byte count differs from the declared size.
    Size,
    /// The destination cannot preserve the required download marker.
    Unmarked,
    /// All candidate names, including numbered alternatives, are occupied.
    Taken,
    /// The temporary file no longer matches the expected identity or contents.
    Changed,
    /// A descriptor was unavailable before temporary file creation.
    #[cfg(target_os = "macos")]
    DescriptorLimit,
    /// Unclassified storage failure.
    Storage,
    /// Cleanup could not confirm removal. The destination may contain residual data.
    Leftover,
}

fn problem(error: io::Error) -> Problem {
    use io::ErrorKind::*;
    match error.kind() {
        NotFound | NotADirectory | Unsupported => Problem::Folder,
        PermissionDenied | ReadOnlyFilesystem => Problem::Denied,
        StorageFull | QuotaExceeded => Problem::Full,
        _ => Problem::Storage,
    }
}

#[cfg(target_os = "macos")]
pub(super) fn descriptor_limit(error: &io::Error) -> bool {
    const ENFILE: i32 = 23;
    const EMFILE: i32 = 24;
    matches!(error.raw_os_error(), Some(ENFILE | EMFILE))
}

#[cfg(target_os = "macos")]
pub(super) fn open_directory(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    const O_DIRECTORY: i32 = 0x0010_0000;
    const O_NOFOLLOW: i32 = 0x0100;
    File::options()
        .read(true)
        .custom_flags(O_DIRECTORY | O_NOFOLLOW)
        .open(path)
}

#[cfg(target_os = "macos")]
pub(super) fn same_file(file: &File, path: &Path) -> bool {
    Found::file(file).is_ok_and(|found| holds(path, found.id, None))
}

/// Keep both handles open while comparing them so that an unlinked file's
/// number cannot be recycled between selection and submission.
pub(super) fn same_source(selected: &File, opened: &File) -> bool {
    matches!(
        (Found::file(selected), Found::file(opened)),
        (Ok(a), Ok(b)) if a.names == 1 && b.names == 1 && a.id == b.id
    )
}

fn open_problem(error: io::Error) -> Problem {
    #[cfg(target_os = "macos")]
    if descriptor_limit(&error) {
        return Problem::DescriptorLimit;
    }
    problem(error)
}

/// Owns a temporary file until publication. Drop attempts cleanup, but callers
/// that need to report cleanup failures must stop the transfer explicitly.
/// Omit `Debug` to avoid exposing local paths.
pub struct Saving {
    folder: PathBuf,
    #[cfg(target_os = "macos")]
    directory: File,
    #[cfg(target_os = "macos")]
    payload: File,
    name: FileName,
    size: u64,
    written: u64,
    digest: Context,
    failed: bool,
    scratch: Option<Scratch>,
}

impl Saving {
    /// Create only after local acceptance. The receiver chooses the directory
    /// and supplies fresh randomness for each temporary file name.
    pub fn start(
        folder: &Path,
        name: FileName,
        size: u64,
        random: [u8; 16],
    ) -> Result<Self, Problem> {
        if size > damson_core::file::MAX_FILE_BYTES {
            return Err(Problem::Size);
        }
        if !folder.is_absolute() {
            return Err(Problem::Folder);
        }
        // Resolve the selected directory once so a retargeted symlink cannot redirect later writes.
        let folder = folder.canonicalize().map_err(problem)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if folder.metadata().map_err(problem)?.mode() & 0o022 != 0 {
                return Err(Problem::Denied);
            }
        }
        // Reserve the directory handle before accepting data. Publication
        // must be able to sync the directory even if no more files can open.
        #[cfg(target_os = "macos")]
        let directory = open_directory(&folder).map_err(open_problem)?;
        let random = u128::from_be_bytes(random);
        let path = folder.join(format!("damson-{random:032x}.part"));
        #[cfg(target_os = "macos")]
        let payload = anonymous(&path.with_extension("data"))?;
        let scratch = Scratch::create(path)?;
        #[cfg(target_os = "macos")]
        if let Err(why) = scratch.check_clone(&payload, &directory) {
            return Err(scratch.remove().err().unwrap_or(why));
        }
        Ok(Self {
            folder,
            #[cfg(target_os = "macos")]
            directory,
            #[cfg(target_os = "macos")]
            payload,
            name,
            size,
            written: 0,
            digest: Context::new(&SHA256),
            failed: false,
            scratch: Some(scratch),
        })
    }

    /// The caller supplies the canonical directory. Keep its identity
    /// across waits and recheck the destination before reporting readiness.
    #[cfg(target_os = "macos")]
    pub(super) fn prepare(
        folder: &Path,
        private: &Path,
        name: FileName,
        size: u64,
        random: [u8; 16],
        mut wait: impl FnMut() -> Result<bool, Problem>,
    ) -> Result<Option<Self>, Problem> {
        use std::os::unix::fs::MetadataExt;

        let id = Found::path(folder).map_err(problem)?.id;
        loop {
            match Self::start(folder, name.clone(), size, random) {
                Err(Problem::DescriptorLimit) => {}
                Err(why) => return Err(why),
                Ok(writer) => {
                    let valid = writer.folder == folder
                        && writer.directory.metadata().is_ok_and(|meta| {
                            meta.mode() & 0o022 == 0 && (meta.dev(), meta.ino()) == id
                        })
                        && Found::path(folder).is_ok_and(|entry| entry.id == id)
                        && outside(folder, private);
                    if !valid {
                        writer.stop()?;
                        return Err(Problem::Folder);
                    }
                    return Ok(Some(writer));
                }
            }
            if !wait()? {
                return Ok(None);
            }
            if Found::path(folder).map_err(problem)?.id != id || !outside(folder, private) {
                return Err(Problem::Folder);
            }
        }
    }

    /// Bytes accepted by the OS. Durability requires a successful `finish`.
    pub fn written(&self) -> u64 {
        self.written
    }

    /// A failed write invalidates the transfer. Only cleanup may follow.
    pub fn write(&mut self, piece: &[u8]) -> Result<(), Problem> {
        let result = self.append(piece);
        self.failed |= result.is_err();
        result
    }

    fn append(&mut self, piece: &[u8]) -> Result<(), Problem> {
        if self.failed || self.scratch.is_none() {
            return Err(Problem::Storage);
        }
        let length = piece.len() as u64;
        if length > self.size - self.written {
            return Err(Problem::Size);
        }
        #[cfg(target_os = "macos")]
        let file = &mut self.payload;
        #[cfg(not(target_os = "macos"))]
        let file = &mut self.scratch.as_mut().ok_or(Problem::Storage)?.file;
        at(Step::Write)
            .and_then(|()| file.write_all(piece))
            .map_err(problem)?;
        self.digest.update(piece);
        self.written += length;
        Ok(())
    }

    /// Verify the received digest against the sender's before publication.
    /// Return the actual local name, including any collision suffix. A cleanup
    /// error can leave a file on disk even when publication reports failure.
    pub fn finish(mut self) -> Result<String, Problem> {
        self.commit()
            .map_err(|why| self.clean().err().unwrap_or(why))
    }

    pub fn stop(mut self) -> Result<(), Problem> {
        self.clean()
    }

    fn clean(&mut self) -> Result<(), Problem> {
        self.scratch.take().map_or(Ok(()), Scratch::remove)
    }

    fn commit(&mut self) -> Result<String, Problem> {
        let Some(scratch) = self.scratch.as_mut().filter(|_| !self.failed) else {
            return Err(Problem::Storage);
        };
        if self.written != self.size {
            return Err(Problem::Size);
        }
        #[cfg(target_os = "macos")]
        let file = &self.payload;
        #[cfg(not(target_os = "macos"))]
        let file = &scratch.file;
        at(Step::Sync)
            .and_then(|()| file.sync_all())
            .map_err(problem)?;
        if file.metadata().map_err(problem)?.len() != self.size {
            return Err(Problem::Changed);
        }

        // Read back through the same handle. A size check alone would miss a
        // change to a previously written piece while the transfer was running.
        let mut reader = file;
        reader.rewind().map_err(problem)?;
        let mut buffer = [0; damson_core::file::CHUNK_BYTES];
        let mut actual = Context::new(&SHA256);
        let mut left = self.size;
        while left > 0 {
            let n = left.min(buffer.len() as u64) as usize;
            reader.read_exact(&mut buffer[..n]).map_err(problem)?;
            actual.update(&buffer[..n]);
            left -= n as u64;
        }
        if actual.finish().as_ref() != self.digest.clone().finish().as_ref() {
            return Err(Problem::Changed);
        }
        #[cfg(windows)]
        scratch.keep_complete()?;
        // A Mac reservation stays empty. Its identity protects against a
        // directory change between the user's acceptance and publication.
        let reserved = if cfg!(target_os = "macos") {
            0
        } else {
            self.size
        };
        if !holds(&scratch.path, scratch.id, Some(reserved)) {
            return Err(Problem::Changed);
        }
        let (name, id) = self.publish()?;
        let target = self.folder.join(&name);
        match self.settle(&target, id) {
            Ok(()) => Ok(name),
            Err(why) if withdraw(&target, id) => Err(why),
            Err(_) => Err(Problem::Leftover),
        }
    }

    fn publish(&self) -> Result<(String, Id), Problem> {
        #[cfg(target_os = "macos")]
        let stamp = mark::stamp(&self.payload)?;
        for name in self.name.candidates() {
            let path = self.folder.join(&name);
            #[cfg(target_os = "macos")]
            let publish = || clone_into(&self.payload, &self.directory, &path);
            #[cfg(not(target_os = "macos"))]
            let publish = || fs::hard_link(&self.scratch.as_ref().unwrap().path, &path);
            match at(Step::Link).and_then(|()| publish()) {
                Ok(()) => {
                    #[cfg(target_os = "macos")]
                    let id = mark::identify(&self.directory, &path, &stamp)?;
                    #[cfg(not(target_os = "macos"))]
                    let id = self.scratch.as_ref().unwrap().id;
                    return Ok((name, id));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(problem(error)),
            }
        }
        Err(Problem::Taken)
    }

    fn settle(&mut self, target: &Path, id: Id) -> Result<(), Problem> {
        self.check(target, id)?;
        // Flush the file after linking because this path cannot sync the directory on Windows.
        #[cfg(windows)]
        if let Some(scratch) = &self.scratch {
            scratch.file.sync_all().map_err(problem)?;
        }
        self.clean()?;
        at(Step::Folder).map_err(problem)?;
        #[cfg(target_os = "macos")]
        {
            // Removing the reservation freed its descriptor. Flush the new
            // inode as well as the directory entry before reporting success.
            sync_clone(target, id)?;
            self.directory.sync_all().map_err(problem)?;
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        File::open(&self.folder)
            .and_then(|folder| folder.sync_all())
            .map_err(problem)?;
        self.check(target, id)
    }

    /// Recheck the published file before and after removing its temporary name.
    fn check(&self, target: &Path, id: Id) -> Result<(), Problem> {
        let marked = at(Step::Check).is_ok() && mark::is_set(target);
        if !holds(target, id, Some(self.size)) {
            Err(Problem::Changed)
        } else if !marked {
            Err(Problem::Unmarked)
        } else {
            Ok(())
        }
    }
}

impl Drop for Saving {
    fn drop(&mut self) {
        let _ = self.clean();
    }
}

/// The file has no directory entry by the time the sender can supply payload
/// bytes. A process exit drops the last descriptor without requiring cleanup.
#[cfg(target_os = "macos")]
fn anonymous(path: &Path) -> Result<File, Problem> {
    let file = create(path).map_err(open_problem)?;
    let id = Found::file(&file).map_err(|_| Problem::Leftover)?.id;
    if !withdraw(path, id) || !Found::file(&file).is_ok_and(|f| f.names == 0) {
        return Err(Problem::Leftover);
    }
    mark::set(&file, path).map_err(|_| Problem::Unmarked)?;
    Ok(file)
}

#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "Publish an anonymous download with fclonefileat"
)]
fn clone_into(file: &File, folder: &File, target: &Path) -> io::Result<()> {
    use std::ffi::{CString, c_char, c_int};
    use std::os::unix::{ffi::OsStrExt, io::AsRawFd};
    unsafe extern "C" {
        fn fclonefileat(src: c_int, dir: c_int, name: *const c_char, flags: u32) -> c_int;
    }
    let leaf = target.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let name = CString::new(leaf.as_bytes())?;
    // A dangling link also occupies a name. Never create its destination.
    const CLONE_NOFOLLOW: u32 = 0x0001;
    // SAFETY: Both descriptors stay open. The leaf is NUL terminated and
    // contains no path separators. The call fails if the name exists.
    if unsafe {
        fclonefileat(
            file.as_raw_fd(),
            folder.as_raw_fd(),
            name.as_ptr(),
            CLONE_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    #[cfg(test)]
    at(Step::Cloned)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn sync_clone(path: &Path, id: Id) -> Result<(), Problem> {
    use std::os::unix::fs::OpenOptionsExt;
    const O_NOFOLLOW: i32 = 0x0100;
    const O_NONBLOCK: i32 = 0x0004;
    let file = File::options()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
        .map_err(problem)?;
    if Found::file(&file).map_err(problem)?.id != id {
        return Err(Problem::Changed);
    }
    mark::clear_stamp(&file).map_err(problem)?;
    file.sync_all().map_err(problem)
}

/// The open handle anchors the identity of the temporary file.
struct Scratch {
    path: PathBuf,
    file: File,
    id: Id,
    #[cfg(windows)]
    delete_pending: bool,
}

impl Scratch {
    fn create(path: PathBuf) -> Result<Self, Problem> {
        let file = at(Step::Create)
            .and_then(|()| create(&path))
            .map_err(open_problem)?;
        // Cleanup must distinguish this file from a replacement at the same path.
        let id = Found::file(&file).map_err(|_| Problem::Leftover)?.id;
        let mut scratch = Self {
            path,
            file,
            id,
            #[cfg(windows)]
            delete_pending: false,
        };
        match scratch.mark() {
            Ok(()) => Ok(scratch),
            Err(why) => Err(scratch.remove().err().unwrap_or(why)),
        }
    }

    fn mark(&mut self) -> Result<(), Problem> {
        at(Step::Mark)
            .and_then(|()| mark::set(&self.file, &self.path))
            .map_err(|_| Problem::Unmarked)?;
        #[cfg(windows)]
        {
            number::delete_on_close(&self.file, true).map_err(problem)?;
            self.delete_pending = true;
        }
        Ok(())
    }

    #[cfg(windows)]
    fn keep_complete(&mut self) -> Result<(), Problem> {
        number::delete_on_close(&self.file, false).map_err(problem)?;
        self.delete_pending = false;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn check_clone(&self, payload: &File, directory: &File) -> Result<(), Problem> {
        let second = self.path.with_extension("test");
        let stamp = mark::stamp(payload)?;
        at(Step::Try)
            .and_then(|()| clone_into(payload, directory, &second))
            .map_err(problem)?;
        let id = mark::identify(directory, &second, &stamp)?;
        let marked = mark::is_set(&second);
        if !withdraw(&second, id) {
            return Err(Problem::Leftover);
        }
        if !marked {
            return Err(Problem::Unmarked);
        }
        Ok(())
    }

    /// Check the file identity before attempting to remove the temporary entry.
    fn remove(self) -> Result<(), Problem> {
        at(Step::Remove).map_err(|_| Problem::Leftover)?;
        #[cfg(windows)]
        if self.delete_pending {
            drop(self.file);
            return match self.path.try_exists() {
                Ok(false) => Ok(()),
                _ => Err(Problem::Leftover),
            };
        }
        let Self { path, file, id, .. } = self;
        if holds(&path, id, None) {
            // Windows requires closing this handle before deletion. Elsewhere, keep it
            // open to prevent reuse of its file ID during the check.
            #[cfg(windows)]
            drop(file);
            return fs::remove_file(path).map_err(|_| Problem::Leftover);
        }
        // A missing path does not prove deletion. The file may have been renamed.
        match Found::file(&file) {
            Ok(found) if found.names == 0 => Ok(()),
            _ => Err(Problem::Leftover),
        }
    }
}

/// Exclusive creation rejects occupied names, including symbolic links.
fn create(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Share read access only. Deny writes, renames and deletion while the handle is open.
        const FILE_SHARE_READ: u32 = 1;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        };
        options
            .access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)
            .share_mode(FILE_SHARE_READ);
    }
    options.open(path)
}

/// Compare directory identities so aliases and different spellings of a
/// private folder cannot turn profile data into an attachment or a download.
pub(super) fn outside(folder: &Path, private: &Path) -> bool {
    let Ok(root) = Found::path(private) else {
        return false;
    };
    folder
        .ancestors()
        .all(|parent| Found::path(parent).is_ok_and(|entry| entry.id != root.id))
}

/// Compare file identity and, when provided, the expected final byte count.
fn holds(path: &Path, id: Id, size: Option<u64>) -> bool {
    Found::path(path).is_ok_and(|found| found.id == id && size.is_none_or(|n| n == found.size))
}

/// Remove a directory entry only after checking its identity. The check and
/// unlink are separate operations. Another process can replace the entry in
/// between, so the destination must be under the local user's control.
fn withdraw(path: &Path, id: Id) -> bool {
    holds(path, id, None) && fs::remove_file(path).is_ok()
}

/// Volume or device ID paired with the file ID on that volume.
type Id = (u64, u64);

struct Found {
    id: Id,
    size: u64,
    /// An unlinked file can remain open with a link count of zero.
    names: u64,
}

#[cfg(unix)]
impl Found {
    fn file(file: &File) -> io::Result<Self> {
        file.metadata().map(Self::new)
    }

    /// Inspect the directory entry without following a symbolic link.
    fn path(path: &Path) -> io::Result<Self> {
        path.symlink_metadata().map(Self::new)
    }

    fn new(meta: fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            id: (meta.dev(), meta.ino()),
            size: meta.len(),
            names: meta.nlink(),
        }
    }
}

#[cfg(windows)]
mod number {
    #![expect(unsafe_code, reason = "Ask Windows for the number of a file")]
    use super::Found;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use std::path::Path;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        GetFileInformationByHandle,
    };

    pub(super) fn delete_on_close(file: &File, delete: bool) -> io::Result<()> {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
        };
        let info = FILE_DISPOSITION_INFO { DeleteFile: delete };
        // SAFETY: The handle has DELETE access and the input pointer and byte
        // count refer to a live FILE_DISPOSITION_INFO for this synchronous call.
        let ok = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfo,
                std::ptr::from_ref(&info).cast(),
                size_of_val(&info) as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn whole([high, low]: [u32; 2]) -> u64 {
        u64::from(high) << 32 | u64::from(low)
    }

    impl Found {
        pub fn file(file: &File) -> io::Result<Self> {
            let mut found = BY_HANDLE_FILE_INFORMATION::default();
            // SAFETY: The handle is open, and the structure has the layout and
            // the size that the function writes.
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut found) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                id: (
                    found.dwVolumeSerialNumber.into(),
                    whole([found.nFileIndexHigh, found.nFileIndexLow]),
                ),
                size: whole([found.nFileSizeHigh, found.nFileSizeLow]),
                names: found.nNumberOfLinks.into(),
            })
        }

        /// Request metadata without data access and inspect the reparse point itself.
        pub fn path(path: &Path) -> io::Result<Self> {
            let file = OpenOptions::new()
                .access_mode(0)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)?;
            Self::file(&file)
        }
    }
}

/// Keep the quarantine attribute on the file across publication.
#[cfg(target_os = "macos")]
mod mark {
    #![expect(
        unsafe_code,
        reason = "Manage the download and temporary clone attributes"
    )]
    use super::{Found, Id, Problem, holds, same_file};
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    const NAME: &CStr = c"com.apple.quarantine";
    const STAMP: &CStr = c"org.damson.download";
    const DOWNLOADED: u32 = 1;
    const XATTR_NOFOLLOW: c_int = 1;

    unsafe extern "C" {
        fn fsetxattr(
            file: c_int,
            name: *const c_char,
            value: *const c_void,
            size: usize,
            position: u32,
            options: c_int,
        ) -> c_int;
        fn fremovexattr(file: c_int, name: *const c_char, options: c_int) -> c_int;
        fn getxattr(
            path: *const c_char,
            name: *const c_char,
            value: *mut c_void,
            size: usize,
            position: u32,
            options: c_int,
        ) -> isize;
    }

    pub fn set(file: &File, _: &Path) -> io::Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs());
        let value = format!("0081;{now:08x};Damson;");
        write(file, NAME, value.as_bytes())
    }

    // fclonefileat creates a new inode without returning its descriptor.
    // Identify each clone by an independent value copied from the anonymous file.
    pub fn stamp(file: &File) -> Result<[u8; 16], Problem> {
        let stamp = crate::runtime::vault::random().map_err(|_| Problem::Storage)?;
        write(file, STAMP, &stamp).map_err(super::problem)?;
        Ok(stamp)
    }

    pub fn identify(directory: &File, path: &Path, stamp: &[u8; 16]) -> Result<Id, Problem> {
        let found = Found::path(path).map_err(|_| Problem::Leftover)?;
        let mut bytes = [0; 16];
        if read(path, STAMP, &mut bytes) != Some(stamp.len())
            || bytes != *stamp
            || !holds(path, found.id, None)
            || !path.parent().is_some_and(|p| same_file(directory, p))
        {
            return Err(Problem::Leftover);
        }
        Ok(found.id)
    }

    pub fn clear_stamp(file: &File) -> io::Result<()> {
        // SAFETY: The descriptor remains open and the name is NUL terminated.
        if unsafe { fremovexattr(file.as_raw_fd(), STAMP.as_ptr(), 0) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn write(file: &File, name: &CStr, value: &[u8]) -> io::Result<()> {
        // SAFETY: The file is open, the name ends with a zero, and exactly the
        // bytes of the value are read before the call returns.
        let result = unsafe {
            fsetxattr(
                file.as_raw_fd(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub(super) fn read(path: &Path, name: &CStr, value: &mut [u8]) -> Option<usize> {
        let path = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: Both texts end with a zero. At most the length of the buffer
        // is written into it.
        let length = unsafe {
            getxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                XATTR_NOFOLLOW,
            )
        };
        usize::try_from(length).ok()
    }

    pub fn is_set(path: &Path) -> bool {
        let mut value = [0_u8; 256];
        read(path, NAME, &mut value)
            .and_then(|length| std::str::from_utf8(value.get(..length)?).ok())
            .and_then(|text| u32::from_str_radix(text.split(';').next()?, 16).ok())
            .is_some_and(|flags| flags & DOWNLOADED != 0)
    }
}

/// Require a readable Internet zone stream on the published file.
#[cfg(windows)]
mod mark {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::path::{Path, PathBuf};

    const INTERNET: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\n";

    fn stream(path: &Path) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(":Zone.Identifier");
        name.into()
    }

    pub fn set(_: &File, path: &Path) -> io::Result<()> {
        let mut stream = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(stream(path))?;
        stream.write_all(INTERNET)?;
        stream.sync_all()
    }

    pub fn is_set(path: &Path) -> bool {
        let mut text = Vec::new();
        File::open(stream(path))
            .and_then(|file| file.take(INTERNET.len() as u64 + 1).read_to_end(&mut text))
            .is_ok()
            && text == INTERNET
    }
}

/// Fail closed on platforms without a supported download marker.
#[cfg(not(any(windows, target_os = "macos")))]
mod mark {
    use std::{fs::File, io, path::Path};

    pub fn set(_: &File, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn is_set(_: &Path) -> bool {
        false
    }
}

/// Failure points exercised by the storage tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd)]
enum Step {
    Create,
    Mark,
    #[cfg(not(windows))]
    Try,
    Write,
    Sync,
    Link,
    #[cfg(all(test, target_os = "macos"))]
    Cloned,
    Check,
    Remove,
    Folder,
}

#[cfg(not(all(test, any(windows, target_os = "macos"))))]
fn at(_: Step) -> io::Result<()> {
    Ok(())
}

#[cfg(all(test, any(windows, target_os = "macos")))]
use tests::at;

#[cfg(test)]
#[cfg(any(windows, target_os = "macos"))]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Fault injection points in execution order.
    const STEPS: &[Step] = &[
        Step::Create,
        Step::Mark,
        #[cfg(not(windows))]
        Step::Try,
        Step::Write,
        Step::Sync,
        Step::Link,
        Step::Check,
        Step::Remove,
        Step::Folder,
    ];

    type Act = Box<dyn FnMut() -> io::Result<()>>;

    thread_local! {
        static ACT: RefCell<Option<(Step, Act)>> = const { RefCell::new(None) };
    }

    /// Install a thread-local callback for each step of the save operation.
    fn when(step: Step, act: impl FnMut() -> io::Result<()> + 'static) {
        ACT.set(Some((step, Box::new(act))));
    }

    fn fail(step: Step) {
        when(step, || Err(io::ErrorKind::StorageFull.into()));
    }

    fn nothing() {
        ACT.set(None);
    }

    pub(super) fn at(step: Step) -> io::Result<()> {
        ACT.with_borrow_mut(|act| match act {
            Some((wanted, act)) if *wanted == step => act(),
            _ => Ok(()),
        })
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            static COUNT: AtomicU64 = AtomicU64::new(0);
            let number = COUNT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("save-{}-{number}", std::process::id()));
            crate::runtime::vault::private_directory(&path, true).unwrap();
            Self(path.canonicalize().unwrap())
        }

        fn list(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }

        fn start(&self, name: &str, size: usize) -> Result<Saving, Problem> {
            static RANDOM: AtomicU64 = AtomicU64::new(1);
            let mut random = [7; 16];
            random[8..].copy_from_slice(&RANDOM.fetch_add(1, Ordering::Relaxed).to_be_bytes());
            Saving::start(&self.0, FileName::new(name).unwrap(), size as u64, random)
        }

        fn save(&self, name: &str, bytes: &[u8]) -> Result<String, Problem> {
            let mut saving = self.start(name, bytes.len())?;
            for piece in bytes.chunks(damson_core::file::CHUNK_BYTES) {
                saving.write(piece)?;
            }
            saving.finish()
        }

        fn read(&self, name: &str) -> Vec<u8> {
            fs::read(self.0.join(name)).unwrap()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn bytes(count: usize) -> Vec<u8> {
        (0..count).map(|i| (i * 31 + i / 251) as u8).collect()
    }

    #[test]
    fn a_complete_file_arrives_unchanged_and_marked() {
        let folder = Folder::new();
        for size in [0, 1, 16 * 1024, 16 * 1024 + 1, 3_000_000] {
            let name = format!("photo {size}.jpg");
            assert_eq!(folder.save(&name, &bytes(size)), Ok(name.clone()));
            assert!(folder.read(&name) == bytes(size));
            assert!(mark::is_set(&folder.0.join(&name)));
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let meta = folder.0.join(&name).symlink_metadata().unwrap();
                assert_eq!((meta.mode() & 0o777, meta.nlink()), (0o600, 1));
                assert!(
                    mark::read(&folder.0.join(&name), c"org.damson.download", &mut [0; 16])
                        .is_none()
                );
            }
        }
        assert_eq!(folder.list().len(), 5);
    }

    #[test]
    fn an_unfinished_file_is_marked_and_shows_no_name() {
        let folder = Folder::new();
        let mut saving = folder.start("secret plan.pdf", 4).unwrap();
        for piece in [b"ab", b"cd"] {
            let [scratch] = &folder.list()[..] else {
                panic!("not a single file");
            };
            assert!(scratch.starts_with("damson-") && scratch.ends_with(".part"));
            assert!(!scratch.contains("secret") && !scratch.contains("pdf"));
            #[cfg(target_os = "macos")]
            {
                assert!(folder.read(scratch).is_empty());
                assert!(mark::is_set(&folder.0.join(scratch)));
                assert_eq!(Found::file(&saving.payload).unwrap().names, 0);
            }
            #[cfg(windows)]
            assert!(File::open(folder.0.join(scratch)).is_err());
            saving.write(piece).unwrap();
        }
        assert_eq!(saving.written(), 4);
        assert_eq!(saving.finish().unwrap(), "secret plan.pdf");
        assert_eq!(folder.list(), ["secret plan.pdf"]);
    }

    #[test]
    fn closing_handles_without_cleanup_leaves_no_download_bytes() {
        let folder = Folder::new();
        let mut saving = folder.start("report.txt", 1024).unwrap();
        saving.write(b"partial").unwrap();
        // Simulate process exit: the OS closes descriptors but stop() and
        // Scratch::remove do not run.
        drop(saving.scratch.take());
        drop(saving);
        #[cfg(target_os = "macos")]
        {
            let entries = folder.list();
            assert_eq!(entries.len(), 1);
            assert!(entries[0].ends_with(".part"));
            assert!(folder.read(&entries[0]).is_empty());
        }
        #[cfg(windows)]
        assert!(folder.list().is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_changed_anonymous_download_cannot_be_published() {
        use std::os::unix::fs::FileExt;
        for overwrite in [false, true] {
            let folder = Folder::new();
            let mut saving = folder.start("report.txt", 3).unwrap();
            saving.write(b"abc").unwrap();
            if overwrite {
                saving.payload.write_all_at(b"xyz", 0).unwrap();
            } else {
                saving.payload.set_len(0).unwrap();
            }
            assert_eq!(saving.finish(), Err(Problem::Changed));
            assert!(folder.list().is_empty());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_replacement_between_cloning_and_identification_is_preserved() {
        for name in ["a.txt", "damson-00000000000000000000000000000000.test"] {
            let folder = Folder::new();
            let path = folder.0.join(name);
            let replaced = path.clone();
            when(Step::Cloned, move || {
                if replaced.exists() {
                    fs::remove_file(&replaced)?;
                    let mut other = create(&replaced)?;
                    mark::set(&other, &replaced)?;
                    if name == "a.txt" {
                        other.write_all(b"xyz")?;
                    }
                }
                Ok(())
            });
            let result = Saving::start(&folder.0, FileName::new("a.txt").unwrap(), 3, [0; 16])
                .and_then(|mut saving| {
                    saving.write(b"abc")?;
                    saving.finish()
                });
            nothing();
            assert_eq!(result, Err(Problem::Leftover));
            assert_eq!(folder.list(), [name]);
            assert_eq!(
                fs::read(path).unwrap(),
                if name == "a.txt" { &b"xyz"[..] } else { &[] }
            );
        }
    }

    #[test]
    fn existing_files_are_never_replaced() {
        let folder = Folder::new();
        fs::write(folder.0.join("photo.jpg"), "mine").unwrap();
        fs::create_dir(folder.0.join("photo (2).jpg")).unwrap();
        assert_eq!(folder.save("photo.jpg", b"new").unwrap(), "photo (3).jpg");
        assert_eq!(folder.save("photo.jpg", b"newer").unwrap(), "photo (4).jpg");
        assert_eq!(folder.read("photo.jpg"), b"mine");
        assert_eq!(folder.read("photo (3).jpg"), b"new");
        // Name collisions follow the destination filesystem's comparison rules.
        let same = folder.0.join("PHOTO.JPG").exists();
        let other = folder.save("PHOTO.JPG", b"loud").unwrap();
        assert_eq!(other == "PHOTO.JPG", !same);
        assert_eq!(folder.read("photo.jpg"), b"mine");
    }

    #[cfg(unix)]
    #[test]
    fn links_in_the_folder_are_not_followed() {
        use std::os::unix::fs::symlink;
        let folder = Folder::new();
        let other = Folder::new();
        fs::write(other.0.join("mine.txt"), "mine").unwrap();
        symlink(other.0.join("mine.txt"), folder.0.join("a.txt")).unwrap();
        symlink(other.0.join("missing.txt"), folder.0.join("b.txt")).unwrap();
        assert_eq!(folder.save("a.txt", b"new").unwrap(), "a (2).txt");
        assert_eq!(folder.save("b.txt", b"new").unwrap(), "b (2).txt");
        assert_eq!(other.list(), ["mine.txt"]);
        assert_eq!(other.read("mine.txt"), b"mine");
    }

    #[test]
    fn a_thousandth_copy_is_refused() {
        let folder = Folder::new();
        for name in FileName::new("a.txt").unwrap().candidates() {
            fs::write(folder.0.join(name), "mine").unwrap();
        }
        assert_eq!(folder.save("a.txt", b"new"), Err(Problem::Taken));
        assert_eq!(folder.list().len(), 999);
        assert!(
            folder
                .list()
                .iter()
                .all(|name| folder.read(name) == b"mine")
        );
    }

    #[test]
    fn a_wrong_size_leaves_nothing() {
        let folder = Folder::new();
        for (size, pieces) in [
            (3, vec!["abcd"]),
            (3, vec!["ab", "cd"]),
            (0, vec!["a"]),
            (3, vec!["abc", "d"]),
        ] {
            let mut saving = folder.start("a.txt", size).unwrap();
            let last = pieces.len() - 1;
            for piece in &pieces[..last] {
                saving.write(piece.as_bytes()).unwrap();
            }
            assert_eq!(saving.write(pieces[last].as_bytes()), Err(Problem::Size));
            // A failed write is terminal even if a subsequent buffer has the expected length.
            assert_eq!(saving.write(b""), Err(Problem::Storage));
            assert_eq!(saving.finish(), Err(Problem::Storage));
            assert!(folder.list().is_empty());
        }
        for given in ["", "ab"] {
            let mut saving = folder.start("a.txt", 3).unwrap();
            saving.write(given.as_bytes()).unwrap();
            assert_eq!(saving.finish(), Err(Problem::Size));
            assert!(folder.list().is_empty());
        }
    }

    #[test]
    fn stopping_or_dropping_removes_the_unfinished_file() {
        let folder = Folder::new();
        for stop in [true, false] {
            let mut saving = folder.start("a.txt", 3).unwrap();
            saving.write(b"ab").unwrap();
            if stop {
                assert_eq!(saving.stop(), Ok(()));
            } else {
                drop(saving);
            }
            assert!(folder.list().is_empty());
        }
    }

    #[cfg(target_os = "macos")]
    impl Folder {
        fn prepare(
            &self,
            private: &Self,
            wait: impl FnMut() -> Result<bool, Problem>,
        ) -> Result<Option<Saving>, Problem> {
            Saving::prepare(
                &self.0,
                &private.0,
                FileName::new("a.txt").unwrap(),
                3,
                [1; 16],
                wait,
            )
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_descriptor_shortage_before_creation_can_wait() {
        let folder = Folder::new();
        let private = Folder::new();
        let mut waits = 0;
        when(Step::Create, || Err(io::Error::from_raw_os_error(24)));
        let mut writer = folder
            .prepare(&private, || {
                assert!(folder.list().is_empty());
                waits += 1;
                if waits == 2 {
                    nothing();
                }
                Ok(true)
            })
            .unwrap()
            .unwrap();
        assert_eq!(waits, 2);
        writer.write(b"abc").unwrap();
        assert_eq!(writer.finish().unwrap(), "a.txt");
        assert_eq!(folder.read("a.txt"), b"abc");

        fail(Step::Create);
        let full = folder.prepare(&private, || panic!("retried a full disk"));
        assert_eq!(full.err(), Some(Problem::Full));
        when(Step::Mark, || Err(io::Error::from_raw_os_error(24)));
        let unmarked = folder.prepare(&private, || panic!("retried after creation"));
        nothing();
        assert_eq!(unmarked.err(), Some(Problem::Unmarked));
        assert_eq!(folder.list(), ["a.txt"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn canceled_or_expired_preparation_leaves_no_file() {
        let folder = Folder::new();
        let private = Folder::new();
        when(Step::Create, || Err(io::Error::from_raw_os_error(23)));
        assert!(folder.prepare(&private, || Ok(false)).unwrap().is_none());
        let expired = folder.prepare(&private, || Err(Problem::DescriptorLimit));
        nothing();
        assert_eq!(expired.err(), Some(Problem::DescriptorLimit));
        assert!(folder.list().is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_replacement_directory_cannot_receive_a_waiting_file() {
        let folder = Folder::new();
        let private = Folder::new();
        let original = private.0.join("original");
        when(Step::Create, || Err(io::Error::from_raw_os_error(24)));
        let result = folder.prepare(&private, || {
            nothing();
            fs::rename(&folder.0, &original).unwrap();
            crate::runtime::vault::private_directory(&folder.0, true).unwrap();
            Ok(true)
        });
        assert_eq!(result.err(), Some(Problem::Folder));
        assert!(folder.list().is_empty());
        fs::remove_dir(original).unwrap();
    }

    #[test]
    fn a_failure_at_any_step_saves_nothing() {
        for &step in STEPS {
            let folder = Folder::new();
            fs::write(folder.0.join("a.txt"), "mine").unwrap();
            fail(step);
            let result = folder.save("a.txt", b"new");
            nothing();
            let expected = match step {
                Step::Mark | Step::Check => Problem::Unmarked,
                Step::Remove => Problem::Leftover,
                _ => Problem::Full,
            };
            assert_eq!(result, Err(expected), "{step:?}");
            let mut list = folder.list();
            if step == Step::Remove {
                assert!(list.pop().unwrap().ends_with(".part"));
            }
            assert_eq!(list, ["a.txt"], "{step:?}");
            assert_eq!(folder.read("a.txt"), b"mine");
        }
    }

    #[test]
    fn a_file_that_cannot_be_removed_is_reported() {
        let folder = Folder::new();
        fail(Step::Remove);
        let stopped = folder.start("a.txt", 3).unwrap().stop();
        let short = folder.start("a.txt", 3).unwrap().finish();
        nothing();
        assert_eq!(stopped, Err(Problem::Leftover));
        assert_eq!(short, Err(Problem::Leftover));
        // The Windows kernel still removes a delete-pending download.
        assert_eq!(folder.list().len(), if cfg!(windows) { 0 } else { 2 });
    }

    /// Simulate another process replacing an entry during publication.
    #[cfg(unix)]
    #[test]
    fn a_file_of_somebody_else_is_never_removed() {
        for real_name in [false, true] {
            for &step in STEPS.iter().filter(|step| **step >= Step::Write) {
                for nth in 1..=2 {
                    let folder = Folder::new();
                    let mut saving = folder.start("a.txt", 3).unwrap();
                    let taken = if real_name {
                        folder.0.join("a.txt")
                    } else {
                        folder.0.join(&folder.list()[0])
                    };
                    let (mut count, path) = (0, taken.clone());
                    when(step, move || {
                        count += 1;
                        if count == nth {
                            let _ = fs::remove_file(&path);
                            fs::write(&path, "theirs").unwrap();
                        }
                        Ok(())
                    });
                    let result = saving.write(b"abc").and_then(|()| saving.finish());
                    nothing();
                    let what = format!("{step:?} {nth} {result:?}");
                    let reached = nth == 1 || step == Step::Check;
                    assert_eq!(
                        taken.exists() && fs::read(&taken).unwrap() == b"theirs",
                        reached,
                        "{what}"
                    );
                    // Report a final name only when it still resolves to the transferred file.
                    match result {
                        Ok(name) => assert_eq!(folder.read(&name), b"abc", "{what}"),
                        Err(why) => assert!(
                            matches!(why, Problem::Changed | Problem::Leftover),
                            "{what}"
                        ),
                    }
                    let mine = folder
                        .list()
                        .iter()
                        .filter(|name| folder.read(name) == b"abc")
                        .count();
                    assert!(mine <= 1, "{what}");
                }
            }
        }
    }

    #[test]
    fn a_missing_mark_is_noticed_at_the_start_and_at_the_end() {
        let folder = Folder::new();
        fail(Step::Mark);
        let start = folder.start("a.txt", 3).err();
        nothing();
        assert_eq!(start, Some(Problem::Unmarked));
        assert!(folder.list().is_empty());

        let mut saving = folder.start("a.txt", 3).unwrap();
        saving.write(b"abc").unwrap();
        fail(Step::Check);
        assert_eq!(saving.finish(), Err(Problem::Unmarked));
        nothing();
        assert!(folder.list().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_changed_unfinished_file_is_not_saved() {
        use std::os::unix::fs::symlink;
        for change in 0..6 {
            let folder = Folder::new();
            let other = Folder::new();
            fs::write(other.0.join("mine.txt"), "abc").unwrap();
            let mut saving = folder.start("a.txt", 3).unwrap();
            saving.write(b"abc").unwrap();
            let scratch = folder.0.join(&folder.list()[0]);
            match change {
                0 => fs::remove_file(&scratch).unwrap(),
                1 => fs::write(&scratch, "abcd").unwrap(),
                2 => fs::write(&scratch, "").unwrap(),
                5 => fs::write(&scratch, "xyz").unwrap(),
                3 => {
                    fs::remove_file(&scratch).unwrap();
                    fs::write(&scratch, "xyz").unwrap();
                }
                _ => {
                    fs::remove_file(&scratch).unwrap();
                    symlink(other.0.join("mine.txt"), &scratch).unwrap();
                }
            }
            if change == 2 {
                // Truncating an already empty reservation does not affect the payload.
                assert_eq!(saving.finish().unwrap(), "a.txt");
                assert_eq!(folder.read("a.txt"), b"abc");
                continue;
            }
            assert_eq!(saving.finish(), Err(Problem::Changed));
            // Cleanup must preserve unrelated replacement files and links.
            assert_eq!(folder.list().len(), usize::from(matches!(change, 3 | 4)));
            assert_eq!(other.read("mine.txt"), b"abc");
        }
    }

    #[test]
    fn only_an_existing_absolute_folder_is_used() {
        let folder = Folder::new();
        fs::write(folder.0.join("file"), "mine").unwrap();
        let start = |path: &Path| {
            Saving::start(path, FileName::new("a.txt").unwrap(), 1, [1; 16])
                .err()
                .unwrap()
        };
        assert_eq!(start(Path::new("")), Problem::Folder);
        assert_eq!(start(Path::new(".")), Problem::Folder);
        assert_eq!(start(&folder.0.join("missing")), Problem::Folder);
        assert_eq!(start(&folder.0.join("file")), Problem::Folder);
        assert_eq!(folder.list(), ["file"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_folder_is_followed_once() {
        use std::os::unix::fs::symlink;
        let place = Folder::new();
        let other = Folder::new();
        let (real, link) = (place.0.join("real"), place.0.join("link"));
        fs::create_dir(&real).unwrap();
        symlink(&real, &link).unwrap();
        let start = || {
            let name = FileName::new("a.txt").unwrap();
            let mut saving = Saving::start(&link, name, 3, [1; 16]).unwrap();
            saving.write(b"abc").unwrap();
            saving
        };
        // Retargeting the symlink must not redirect a transfer already in progress.
        let saving = start();
        fs::remove_file(&link).unwrap();
        symlink(&other.0, &link).unwrap();
        assert_eq!(saving.finish().unwrap(), "a.txt");
        assert_eq!(fs::read(real.join("a.txt")).unwrap(), b"abc");
        // Replacing the directory must not publish the file into its replacement.
        fs::remove_file(&link).unwrap();
        symlink(&real, &link).unwrap();
        let saving = start();
        fs::rename(&real, place.0.join("moved")).unwrap();
        symlink(&other.0, &real).unwrap();
        assert_eq!(saving.finish(), Err(Problem::Leftover));
        assert!(other.list().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_without_permission_is_reported() {
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new();
        let allow =
            |mode| fs::set_permissions(&folder.0, fs::Permissions::from_mode(mode)).unwrap();
        allow(0o500);
        assert_eq!(folder.start("a.txt", 3).err(), Some(Problem::Denied));
        allow(0o700);
        let mut saving = folder.start("a.txt", 3).unwrap();
        saving.write(b"abc").unwrap();
        allow(0o500);
        let result = saving.finish();
        allow(0o700);
        assert_eq!(result, Err(Problem::Leftover));
        assert_eq!(folder.list().len(), 1);
        assert!(folder.list()[0].ends_with(".part"));
    }

    #[test]
    fn a_repeated_random_name_touches_nothing() {
        let folder = Folder::new();
        let name = || FileName::new("a.txt").unwrap();
        let mut first = Saving::start(&folder.0, name(), 3, [9; 16]).unwrap();
        first.write(b"abc").unwrap();
        let second = Saving::start(&folder.0, name(), 3, [9; 16]);
        // Windows denies opening a delete-pending name. On macOS exclusive
        // creation finds the existing reservation instead.
        #[cfg(windows)]
        assert_eq!(second.err(), Some(Problem::Denied));
        #[cfg(target_os = "macos")]
        assert_eq!(second.err(), Some(Problem::Storage));
        assert_eq!(first.finish().unwrap(), "a.txt");
        assert_eq!(folder.list(), ["a.txt"]);
        assert_eq!(folder.read("a.txt"), b"abc");
    }

    #[test]
    fn files_with_the_same_name_can_arrive_together() {
        let folder = Folder::new();
        let mut names: Vec<_> = std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..8_usize)
                .map(|i| {
                    let folder = &folder;
                    scope.spawn(move || {
                        let content = vec![i as u8; 50_000 + i];
                        let name = folder.save("a.txt", &content).unwrap();
                        assert!(folder.read(&name) == content);
                        name
                    })
                })
                .collect();
            jobs.into_iter().map(|job| job.join().unwrap()).collect()
        });
        names.sort();
        assert_eq!(names, folder.list());
        assert_eq!(names.len(), 8);
    }
}
