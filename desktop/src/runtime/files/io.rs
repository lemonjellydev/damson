//! One bounded disk job per active transfer. Opening the source pins the
//! chosen file, but no bytes are read until the recipient accepts.
use super::super::vault;
use super::pictures::Receive;
use super::save::{Problem, Saving};
use crate::link::{FileName, FileProblem, RowId};
use damson_core::IncomingKey;
use damson_core::file::{CHUNK_BYTES, MAX_FILE_BYTES, WINDOW_BYTES};
use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;

const PIECES: usize = WINDOW_BYTES as usize / CHUNK_BYTES;

pub(super) enum ReadEvent {
    Open(FileName, u64),
    Data(Vec<u8>),
    End,
    Failed(FileProblem),
}

pub(super) struct Reader {
    pub events: Receiver<ReadEvent>,
    begin: Option<SyncSender<()>>,
}

impl Reader {
    pub fn open(root: PathBuf, path: PathBuf) -> Result<Self, FileProblem> {
        let (go, start) = mpsc::sync_channel(1);
        let (tx, events) = mpsc::sync_channel(PIECES);
        thread::Builder::new()
            .spawn(move || {
                if let Err(why) = read_file(&root, &path, &tx, start) {
                    let _ = tx.send(ReadEvent::Failed(why));
                }
            })
            .map_err(|_| FileProblem::Busy)?;
        Ok(Self {
            events,
            begin: Some(go),
        })
    }
    pub fn start(&mut self) -> bool {
        self.begin.take().is_some_and(|s| s.try_send(()).is_ok())
    }
}

/// The window may show a size before sending. Never follow a final link
/// or access a redirected Windows path just to display a preview.
pub(crate) fn measure(path: &Path) -> Result<u64, FileProblem> {
    let parent = path.parent().ok_or(FileProblem::NotAFile)?;
    if !local_path(parent) {
        return Err(FileProblem::Elsewhere);
    }
    let size = source_info(path)?.len();
    if size > MAX_FILE_BYTES {
        return Err(FileProblem::TooLarge);
    }
    Ok(size)
}

fn local_path(folder: &Path) -> bool {
    #[cfg(windows)]
    return super::super::win32::local_folder(folder);
    #[cfg(not(windows))]
    folder.is_absolute()
}

fn source_info(path: &Path) -> Result<Metadata, FileProblem> {
    let meta = path.symlink_metadata().map_err(|_| FileProblem::Read)?;
    if !meta.is_file() {
        return Err(FileProblem::NotAFile);
    }
    #[cfg(windows)]
    if !super::super::win32::ordinary(&meta) {
        return Err(FileProblem::Elsewhere);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(FileProblem::NotAFile);
        }
    }
    Ok(meta)
}

pub(super) fn ordinary_folder(root: &Path, folder: &Path) -> Option<PathBuf> {
    if !local_path(folder) {
        return None;
    }
    let folder = folder.canonicalize().ok()?;
    let private = root.canonicalize().ok()?;
    if !super::save::outside(&folder, &private) {
        return None;
    }
    Some(folder)
}

fn source(path: &Path) -> Result<(File, Metadata), FileProblem> {
    use FileProblem::{NotAFile, Read};
    #[cfg(unix)]
    let before = source_info(path)?;
    #[cfg(not(unix))]
    source_info(path)?;
    #[cfg(windows)]
    let file = super::super::win32::read_file(path).map_err(|_| Read)?;
    #[cfg(not(windows))]
    let file = {
        let mut options = File::options();
        options.read(true);
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Do not follow a replacement link or wait on a substituted FIFO.
            const O_NOFOLLOW: i32 = 0x100;
            const O_NONBLOCK: i32 = 0x04;
            options.custom_flags(O_NOFOLLOW | O_NONBLOCK);
        }
        options.open(path).map_err(|_| Read)?
    };
    let meta = file.metadata().map_err(|_| Read)?;
    if !meta.is_file() {
        return Err(NotAFile);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != before.dev() || meta.ino() != before.ino() || meta.nlink() != 1 {
            return Err(NotAFile);
        }
    }
    Ok((file, meta))
}

fn read_file(
    root: &Path,
    path: &Path,
    tx: &SyncSender<ReadEvent>,
    start: Receiver<()>,
) -> Result<(), FileProblem> {
    let leaf = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or(FileProblem::InvalidName)?;
    let name = FileName::new(leaf).map_err(|_| FileProblem::InvalidName)?;
    let parent = path.parent().ok_or(FileProblem::NotAFile)?;
    if !local_path(parent) {
        return Err(FileProblem::Elsewhere);
    }
    let folder = ordinary_folder(root, parent).ok_or(FileProblem::NotAFile)?;
    let (mut file, meta) = source(&folder.join(leaf))?;
    let size = meta.len();
    if size > MAX_FILE_BYTES {
        return Err(FileProblem::TooLarge);
    }
    let changed = meta.modified().map_err(|_| FileProblem::Read)?;
    if tx.send(ReadEvent::Open(name, size)).is_err() || start.recv().is_err() {
        return Ok(());
    }
    let unchanged = |file: &File| {
        file.metadata()
            .is_ok_and(|m| m.len() == size && m.modified().ok() == Some(changed))
    };
    let mut left = size;
    while left > 0 {
        if !unchanged(&file) {
            return Err(FileProblem::Read);
        }
        let mut data = vec![0; left.min(CHUNK_BYTES as u64) as usize];
        file.read_exact(&mut data).map_err(|_| FileProblem::Read)?;
        left -= data.len() as u64;
        if tx.send(ReadEvent::Data(data)).is_err() {
            return Ok(());
        }
    }
    if file.read(&mut [0]).map_err(|_| FileProblem::Read)? != 0 || !unchanged(&file) {
        return Err(FileProblem::Read);
    }
    let _ = tx.send(ReadEvent::End);
    Ok(())
}

pub(super) enum WriteEvent {
    Ready,
    AwaitChoice,
    Written(u64),
    Published(String),
    Retained { width: u32, height: u32 },
    Failed(FileProblem),
    Stopped,
}

enum Action {
    Write(u64, Vec<u8>),
    Finish(IncomingKey, RowId),
}

pub(super) struct Writer {
    tx: Option<SyncSender<Action>>,
    pub events: Receiver<WriteEvent>,
}

impl Writer {
    pub fn open(
        root: PathBuf,
        folder: PathBuf,
        name: FileName,
        size: u64,
    ) -> Result<Self, FileProblem> {
        Self::spawn(move |rx, report| write_file(&root, &folder, name, size, rx, report))
    }

    pub fn picture(receive: Receive, automatic: bool) -> Result<Self, FileProblem> {
        Self::spawn(move |rx, report| receive_picture(receive, automatic, rx, report))
    }

    fn spawn(
        job: impl FnOnce(Receiver<Action>, &SyncSender<WriteEvent>) -> Result<WriteEvent, FileProblem>
        + Send
        + 'static,
    ) -> Result<Self, FileProblem> {
        let (tx, rx) = mpsc::sync_channel(PIECES);
        // Even after the last allowed piece, shutdown must be able to
        // deliver a cleanup error without waiting for a progress consumer.
        let (report, events) = mpsc::sync_channel(PIECES + 2);
        thread::Builder::new()
            .spawn(move || {
                let result = job(rx, &report);
                let _ = report.send(result.unwrap_or_else(WriteEvent::Failed));
            })
            .map_err(|_| FileProblem::Busy)?;
        Ok(Self {
            tx: Some(tx),
            events,
        })
    }
    pub fn write(&self, offset: u64, bytes: Vec<u8>) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|s| s.try_send(Action::Write(offset, bytes)).is_ok())
    }
    pub fn finish(&mut self, key: IncomingKey, row: RowId) -> bool {
        self.tx
            .take()
            .is_some_and(|s| s.try_send(Action::Finish(key, row)).is_ok())
    }
    pub fn stop(&mut self) {
        self.tx.take();
    }
}

pub(super) fn problem(why: Problem) -> FileProblem {
    match why {
        Problem::Full => FileProblem::Full,
        #[cfg(target_os = "macos")]
        Problem::DescriptorLimit => FileProblem::Write,
        Problem::Folder | Problem::Denied | Problem::Taken | Problem::Unmarked => {
            FileProblem::Folder
        }
        Problem::Leftover => FileProblem::Leftover,
        Problem::Size | Problem::Changed | Problem::Storage => FileProblem::Write,
    }
}

fn receive_picture(
    receive: Receive,
    automatic: bool,
    rx: Receiver<Action>,
    tx: &SyncSender<WriteEvent>,
) -> Result<WriteEvent, FileProblem> {
    let Some(mut data) = receive.allocate(automatic)? else {
        return Ok(WriteEvent::AwaitChoice);
    };
    if tx.send(WriteEvent::Ready).is_ok() {
        while let Ok(command) = rx.recv() {
            match command {
                Action::Write(offset, bytes) => {
                    let bytes = zeroize::Zeroizing::new(bytes);
                    if bytes.is_empty()
                        || bytes.len() > CHUNK_BYTES
                        || data.len() as u64 != offset
                        || (data.len() + bytes.len()) as u64 > receive.size
                    {
                        return Err(FileProblem::Write);
                    }
                    data.extend_from_slice(&bytes);
                    if tx.send(WriteEvent::Written(data.len() as u64)).is_err() {
                        break;
                    }
                }
                Action::Finish(key, row) => {
                    let (width, height) = receive.publish(key, row, data)?;
                    return Ok(WriteEvent::Retained { width, height });
                }
            }
        }
    }
    Ok(WriteEvent::Stopped)
}

fn write_file(
    root: &Path,
    folder: &Path,
    name: FileName,
    size: u64,
    rx: Receiver<Action>,
    tx: &SyncSender<WriteEvent>,
) -> Result<WriteEvent, FileProblem> {
    let folder = ordinary_folder(root, folder).ok_or(FileProblem::Folder)?;
    let random = vault::random().map_err(|_| FileProblem::Write)?;
    #[cfg(target_os = "macos")]
    let mut writer = {
        use std::sync::mpsc::RecvTimeoutError;
        use std::time::{Duration, Instant};

        // A relay check can occupy the last descriptor for up to three
        // seconds. The sender cannot transmit until we report Ready.
        const WAIT: Duration = Duration::from_secs(3);
        const RETRY: Duration = Duration::from_millis(100);
        let deadline = Instant::now() + WAIT;
        let private = root.canonicalize().map_err(|_| FileProblem::Folder)?;
        let prepared = Saving::prepare(&folder, &private, name, size, random, || {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Problem::DescriptorLimit);
            }
            match rx.recv_timeout(RETRY.min(remaining)) {
                Err(RecvTimeoutError::Disconnected) => return Ok(false),
                Err(RecvTimeoutError::Timeout) => {}
                Ok(_) => return Err(Problem::Storage),
            }
            if Instant::now() >= deadline {
                return Err(Problem::DescriptorLimit);
            }
            Ok(true)
        })
        .map_err(problem)?;
        let Some(writer) = prepared else {
            return Ok(WriteEvent::Stopped);
        };
        writer
    };
    #[cfg(not(target_os = "macos"))]
    let mut writer = Saving::start(&folder, name, size, random).map_err(problem)?;
    if tx.send(WriteEvent::Ready).is_ok() {
        while let Ok(command) = rx.recv() {
            match command {
                Action::Write(offset, bytes) => {
                    let result = if bytes.is_empty()
                        || bytes.len() > CHUNK_BYTES
                        || writer.written() != offset
                    {
                        Err(Problem::Size)
                    } else {
                        writer.write(&bytes)
                    };
                    if let Err(why) = result {
                        writer.stop().map_err(problem)?;
                        return Err(problem(why));
                    }
                    if tx.send(WriteEvent::Written(writer.written())).is_err() {
                        break;
                    }
                }
                Action::Finish(..) => {
                    return writer.finish().map(WriteEvent::Published).map_err(problem);
                }
            }
        }
    }
    writer.stop().map_err(problem)?;
    Ok(WriteEvent::Stopped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn an_attachment_preview_does_not_follow_links() {
        use std::{fs, os::unix::fs::symlink};
        let dir = std::env::temp_dir().join(format!("damson-preview-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let original = dir.join("a.bin");
        fs::write(&original, b"private").unwrap();
        let link = dir.join("alias");
        symlink(&original, &link).unwrap();
        let result = measure(&link);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(result, Err(FileProblem::NotAFile));
    }

    #[test]
    fn the_disk_tells_files_from_folders_and_large_ones() {
        let dir = std::env::temp_dir().join(format!("damson-measure-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("a.bin");
        assert_eq!(measure(&path), Err(FileProblem::Read));
        assert_eq!(measure(&dir), Err(FileProblem::NotAFile));
        // Only its length is set, so it takes no room.
        let file = std::fs::File::create(&path).unwrap();
        for (length, wanted) in [
            (0, Ok(0)),
            (MAX_FILE_BYTES, Ok(MAX_FILE_BYTES)),
            (MAX_FILE_BYTES + 1, Err(FileProblem::TooLarge)),
        ] {
            file.set_len(length).unwrap();
            assert_eq!(measure(&path), wanted);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
