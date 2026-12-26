//! An accepted file stays under a random, marked name in a user-selected
//! folder until the full contents have been synchronized and checked.
//! Publication uses an exclusive hard link and never replaces an existing name.
//! Use an ordinary local folder under the user's control. Identity checks
//! cannot prevent another process changing a path between a check and unlink.
use aws_lc_rs::digest::{Context, SHA256};
use damson_core::file::FileName;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

/// Why nothing was saved. It says nothing about the file or the folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// The folder is gone or can't hold the file safely. Offer another one.
    Folder,
    /// The system doesn't let Damson write there.
    Denied,
    /// The disk is full.
    Full,
    /// More or fewer bytes than announced.
    Size,
    /// The file can't be marked as downloaded. Offer another folder.
    Unmarked,
    /// All numbered names are taken as well.
    Taken,
    /// Something else touched the unfinished file.
    Changed,
    /// Any other failure of the disk.
    Storage,
    /// It failed, and a file could not be removed from the folder again.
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

/// One unfinished file. Dropping it removes the file again.
///
/// It has no `Debug`, because names of files and folders are private.
pub struct Saving {
    folder: PathBuf,
    name: FileName,
    size: u64,
    written: u64,
    digest: Context,
    failed: bool,
    scratch: Option<Scratch>,
}

impl Saving {
    /// The folder is my own choice, never the friend's. `random` must be fresh
    /// for every file. Only call this after I accepted the file.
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
        // My folder may be a link. Follow it once and stay there.
        let folder = folder.canonicalize().map_err(problem)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if folder.metadata().map_err(problem)?.mode() & 0o022 != 0 {
                return Err(Problem::Denied);
            }
        }
        let random = u128::from_be_bytes(random);
        let scratch = Scratch::create(folder.join(format!("damson-{random:032x}.part")))?;
        Ok(Self {
            folder,
            name,
            size,
            written: 0,
            digest: Context::new(&SHA256),
            failed: false,
            scratch: Some(scratch),
        })
    }

    /// Bytes handed to the system so far. They can still be lost until `finish`.
    pub fn written(&self) -> u64 {
        self.written
    }

    /// After an error only `stop` is left.
    pub fn write(&mut self, piece: &[u8]) -> Result<(), Problem> {
        let result = self.append(piece);
        self.failed |= result.is_err();
        result
    }

    fn append(&mut self, piece: &[u8]) -> Result<(), Problem> {
        let Some(scratch) = self.scratch.as_mut().filter(|_| !self.failed) else {
            return Err(Problem::Storage);
        };
        let length = piece.len() as u64;
        if length > self.size - self.written {
            return Err(Problem::Size);
        }
        at(Step::Write)
            .and_then(|()| scratch.file.write_all(piece))
            .map_err(problem)?;
        self.digest.update(piece);
        self.written += length;
        Ok(())
    }

    /// Compare the hash of all pieces with the friend's before calling this.
    ///
    /// Returns the name in the folder, which can have a number. Only then is
    /// the file complete. A cleanup failure can leave a file behind.
    pub fn finish(mut self) -> Result<String, Problem> {
        self.commit()
            .map_err(|why| self.clean().err().unwrap_or(why))
    }

    /// Remove the unfinished file.
    pub fn stop(mut self) -> Result<(), Problem> {
        self.clean()
    }

    fn clean(&mut self) -> Result<(), Problem> {
        self.scratch.take().map_or(Ok(()), Scratch::remove)
    }

    fn commit(&mut self) -> Result<String, Problem> {
        let Some(scratch) = self.scratch.as_ref().filter(|_| !self.failed) else {
            return Err(Problem::Storage);
        };
        if self.written != self.size {
            return Err(Problem::Size);
        }
        at(Step::Sync)
            .and_then(|()| scratch.file.sync_all())
            .map_err(problem)?;
        let id = scratch.id;
        if !holds(&scratch.path, id, Some(self.size)) {
            return Err(Problem::Changed);
        }

        // Read back through the same handle. A size check alone would miss a
        // change to a previously written piece while the transfer was running.
        let mut reader = &scratch.file;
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
        let name = self.link(&scratch.path)?;
        let target = self.folder.join(&name);
        match self.settle(&target, id) {
            Ok(()) => Ok(name),
            Err(why) if withdraw(&target, id) => Err(why),
            Err(_) => Err(Problem::Leftover),
        }
    }

    /// Give the file its name. A link fails if the name is taken, while a
    /// rename would replace the other file.
    fn link(&self, scratch: &Path) -> Result<String, Problem> {
        for name in self.name.candidates() {
            match at(Step::Link).and_then(|()| fs::hard_link(scratch, self.folder.join(&name))) {
                Ok(()) => return Ok(name),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(problem(error)),
            }
        }
        Err(Problem::Taken)
    }

    fn settle(&mut self, target: &Path, id: Id) -> Result<(), Problem> {
        self.check(target, id)?;
        // Windows can't sync a folder. This writes the new name as well.
        #[cfg(windows)]
        if let Some(scratch) = &self.scratch {
            scratch.file.sync_all().map_err(problem)?;
        }
        self.clean()?;
        at(Step::Folder).map_err(problem)?;
        #[cfg(not(windows))]
        File::open(&self.folder)
            .and_then(|folder| folder.sync_all())
            .map_err(problem)?;
        self.check(target, id)
    }

    /// As soon as the name can be seen, and again after the other one is gone.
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

/// The open file under its random name.
struct Scratch {
    path: PathBuf,
    file: File,
    id: Id,
}

impl Scratch {
    fn create(path: PathBuf) -> Result<Self, Problem> {
        let file = at(Step::Create)
            .and_then(|()| create(&path))
            .map_err(problem)?;
        // Without its identity it can't be told from the file of somebody else.
        let id = Found::file(&file).map_err(|_| Problem::Leftover)?.id;
        let scratch = Self { path, file, id };
        match scratch.mark() {
            Ok(()) => Ok(scratch),
            Err(why) => Err(scratch.remove().err().unwrap_or(why)),
        }
    }

    fn mark(&self) -> Result<(), Problem> {
        at(Step::Mark)
            .and_then(|()| mark::set(&self.file, &self.path))
            .map_err(|_| Problem::Unmarked)?;
        // The disk may know no links, or keep the mark beside the file. Find
        // out while the file is empty. Windows keeps it inside the file, and
        // doesn't remove a second name while the file is open.
        #[cfg(not(windows))]
        {
            let second = self.path.with_extension("test");
            at(Step::Try)
                .and_then(|()| fs::hard_link(&self.path, &second))
                .map_err(problem)?;
            let marked = mark::is_set(&second);
            if !withdraw(&second, self.id) {
                return Err(Problem::Leftover);
            }
            if !marked {
                return Err(Problem::Unmarked);
            }
        }
        Ok(())
    }

    /// Remove my file, but not another one that has its name now.
    fn remove(self) -> Result<(), Problem> {
        let Self { path, file, id } = self;
        at(Step::Remove).map_err(|_| Problem::Leftover)?;
        if holds(&path, id, None) {
            // Windows removes a file only after it is closed. Elsewhere it
            // stays open, so that its identity can't pass to another file.
            #[cfg(windows)]
            drop(file);
            return fs::remove_file(path).map_err(|_| Problem::Leftover);
        }
        // Somebody removed it, or gave it another name.
        match Found::file(&file) {
            Ok(found) if found.names == 0 => Ok(()),
            _ => Err(Problem::Leftover),
        }
    }
}

/// Fails if the name exists, even as a link. Never makes a file executable.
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
        // Others can read. Nobody can change, move or remove it meanwhile.
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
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

/// Whether the name belongs to my file, and to all of it if the size is given.
fn holds(path: &Path, id: Id, size: Option<u64>) -> bool {
    Found::path(path).is_ok_and(|found| found.id == id && size.is_none_or(|n| n == found.size))
}

/// Take a name back, but never from a file of somebody else.
///
/// The system has no call that compares and removes at once. A program of mine
/// that puts another file there in this very moment would lose it.
fn withdraw(path: &Path, id: Id) -> bool {
    holds(path, id, None) && fs::remove_file(path).is_ok()
}

/// The disk and the number of the file on it.
type Id = (u64, u64);

struct Found {
    id: Id,
    size: u64,
    /// Zero after the last name of an open file was removed.
    names: u64,
}

#[cfg(unix)]
impl Found {
    fn file(file: &File) -> io::Result<Self> {
        file.metadata().map(Self::new)
    }

    /// Links aren't followed.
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

        /// Links aren't followed. Asks for no access, so it never disturbs.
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
    #![expect(unsafe_code, reason = "Set and read one attribute of a file")]
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    const NAME: &CStr = c"com.apple.quarantine";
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
        // SAFETY: The file is open, the name ends with a zero, and exactly the
        // bytes of the value are read before the call returns.
        let result = unsafe {
            fsetxattr(
                file.as_raw_fd(),
                NAME.as_ptr(),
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

    pub fn is_set(path: &Path) -> bool {
        let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        let mut value = [0_u8; 256];
        // SAFETY: Both texts end with a zero. At most the length of the buffer
        // is written into it.
        let length = unsafe {
            getxattr(
                path.as_ptr(),
                NAME.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                XATTR_NOFOLLOW,
            )
        };
        usize::try_from(length)
            .ok()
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

/// Other systems have no common mark that they check. Save nothing there.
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

    /// In the order in which they happen.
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

    /// Do something every time a step is reached in this thread.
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

    /// An empty folder of its own for every test.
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
            assert_eq!(folder.read(scratch).len() as u64, saving.written());
            assert!(mark::is_set(&folder.0.join(scratch)));
            saving.write(piece).unwrap();
        }
        assert_eq!(saving.written(), 4);
        assert_eq!(saving.finish().unwrap(), "secret plan.pdf");
        assert_eq!(folder.list(), ["secret plan.pdf"]);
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
        // The disk decides whether two names are the same.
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
            // Nothing goes on after an error, not even with the right bytes.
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
        assert_eq!(folder.list().len(), 2);
    }

    /// Another program takes one of the two names while the file is saved.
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
                    // Whatever happened, a name is only reported for my file.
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
            assert_eq!(saving.finish(), Err(Problem::Changed));
            // Only a file or a link that somebody else put there stays.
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
        // The link leads elsewhere now. The file still goes where it started.
        let saving = start();
        fs::remove_file(&link).unwrap();
        symlink(&other.0, &link).unwrap();
        assert_eq!(saving.finish().unwrap(), "a.txt");
        assert_eq!(fs::read(real.join("a.txt")).unwrap(), b"abc");
        // The folder itself is replaced. Nothing is saved in the new one.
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
        assert_eq!(second.err(), Some(Problem::Storage));
        assert_eq!(first.finish().unwrap(), "a.txt");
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
