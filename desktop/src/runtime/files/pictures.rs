//! Retained copies stay inside the profile. A reader must resolve a committed
//! incoming history row before it can request pixels or an export.
use super::{io, save::Saving};
use crate::link::*;
use crate::picture::Picture;
use crate::runtime::{
    Worker,
    vault::{self, Secret},
};
use damson_core::{IncomingKey, PeerId, file::CHUNK_BYTES};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, TryRecvError},
};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const MAX_COPIES: usize = 1024;
const MAX_STORAGE: u64 = 256 * 1024 * 1024;
// Leave one quarter of both limits for pictures explicitly selected with View.
const AUTO_COPIES: usize = MAX_COPIES * 3 / 4;
const AUTO_STORAGE: u64 = MAX_STORAGE * 3 / 4;
const WINDOW: Duration = Duration::from_secs(60);
const MAX_RECEIVES: usize = 8;
const MAX_MANUAL_RETRIES: usize = 64;
const WINDOW_BYTES: u64 = 24 * 1024 * 1024;

type Result<T> = std::result::Result<T, FileProblem>;
type Decode = fn(MediaKind, &[u8]) -> Result<Picture>;

pub(in crate::runtime) struct Pictures {
    store: Storage,
    pub(super) decoder: Decode,
    receiving: Arc<AtomicBool>,
    recent: VecDeque<Arc<Admission>>,
    preview: Option<ReadJob>,
    export: Option<ReadJob>,
    // Keep retry decisions across reconnects, scoped to this open profile.
    manual: VecDeque<(PeerId, FileName, u64)>,
}

// Only the disk worker can tell whether the automatic reserve applies.
// A deferred offer has transferred no bytes and needs a new manual decision.
struct Admission {
    start: Instant,
    size: u64,
    deferred: AtomicBool,
}

struct ReadJob {
    chat: ChatId,
    row: RowId,
    outcome: Receiver<Tell>,
}

#[derive(Clone)]
struct Storage {
    dir: PathBuf,
    key: Secret,
}

pub(super) struct Receive {
    storage: Storage,
    active: Arc<AtomicBool>,
    admission: Arc<Admission>,
    decoder: Decode,
    kind: MediaKind,
    name: FileName,
    pub(super) size: u64,
}

impl Drop for Receive {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
    }
}

impl Pictures {
    pub(in crate::runtime) fn new(dir: PathBuf, key: Secret) -> Self {
        Self {
            store: Storage {
                dir: dir.join("pictures"),
                key,
            },
            receiving: Arc::default(),
            decoder: super::decoder::preview,
            recent: VecDeque::new(),
            preview: None,
            export: None,
            manual: VecDeque::new(),
        }
    }

    pub(super) fn requires_save_offer(&self, peer: PeerId, name: &FileName, size: u64) -> bool {
        self.manual
            .iter()
            .any(|(id, file, bytes)| *id == peer && file == name && *bytes == size)
    }

    pub(super) fn preview_failed(&mut self, peer: PeerId, name: &FileName, size: u64) {
        if self.requires_save_offer(peer, name, size) {
            return;
        }
        if self.manual.len() == MAX_MANUAL_RETRIES {
            self.manual.pop_front();
        }
        self.manual.push_back((peer, name.clone(), size));
    }

    pub(super) fn receive(&mut self, name: FileName, size: u64) -> Result<Receive> {
        let kind = preview_kind(&name, size).ok_or(FileProblem::Preview)?;
        let now = Instant::now();
        if self.receiving.load(Ordering::Acquire) {
            return Err(FileProblem::Busy);
        }
        self.recent.retain(|a| {
            now.duration_since(a.start) < WINDOW && !a.deferred.load(Ordering::Relaxed)
        });
        if self.recent.len() >= MAX_RECEIVES
            || self.recent.iter().map(|a| a.size).sum::<u64>() + size > WINDOW_BYTES
        {
            return Err(FileProblem::Busy);
        }
        let admission = Arc::new(Admission {
            start: now,
            size,
            deferred: AtomicBool::new(false),
        });
        self.recent.push_back(admission.clone());
        self.receiving.store(true, Ordering::Relaxed);
        Ok(Receive {
            admission,
            storage: self.store.clone(),
            active: self.receiving.clone(),
            decoder: self.decoder,
            kind,
            name,
            size,
        })
    }

    fn slot(&mut self, exporting: bool) -> &mut Option<ReadJob> {
        if exporting {
            &mut self.export
        } else {
            &mut self.preview
        }
    }

    pub(super) fn poll(&mut self, out: &super::Output) -> bool {
        for exporting in [false, true] {
            let slot = self.slot(exporting);
            let Some(job) = slot else { continue };
            let result = match job.outcome.try_recv() {
                Ok(event) => event,
                Err(TryRecvError::Empty) => continue,
                Err(TryRecvError::Disconnected) => {
                    failure(job.chat, job.row, exporting, FileProblem::Read)
                }
            };
            *slot = None;
            out.emit(result);
        }
        self.preview.is_some() || self.export.is_some()
    }
}

fn disk(why: ProfileProblem) -> FileProblem {
    if why == ProfileProblem::DiskFull {
        FileProblem::Full
    } else {
        FileProblem::Write
    }
}

impl Receive {
    /// One writer owns admission across all conversations in this profile.
    /// Include abandoned ciphertext and temporary files in the quota.
    pub(super) fn allocate(&self, automatic: bool) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let dir = &self.storage.dir;
        vault::private_directory(dir.parent().ok_or(FileProblem::Write)?, false).map_err(disk)?;
        if !dir.try_exists().map_err(|_| FileProblem::Write)? {
            vault::private_directory(dir, true).map_err(disk)?;
            #[cfg(unix)]
            fs::File::open(dir.parent().ok_or(FileProblem::Write)?)
                .and_then(|f| f.sync_all())
                .map_err(|_| FileProblem::Write)?;
        }
        vault::private_directory(dir, false).map_err(disk)?;
        let mut total = self.size + vault::OVERHEAD as u64;
        let mut count = 1;
        for (index, item) in fs::read_dir(dir)
            .map_err(|_| FileProblem::Write)?
            .enumerate()
        {
            if index >= MAX_COPIES {
                return Err(FileProblem::PictureStorage);
            }
            let meta = item
                .and_then(|e| e.metadata())
                .map_err(|_| FileProblem::Write)?;
            if !meta.is_file() {
                return Err(FileProblem::Write);
            }
            count += 1;
            total = total.saturating_add(meta.len());
            if total > MAX_STORAGE {
                return Err(FileProblem::PictureStorage);
            }
        }
        if automatic && (count > AUTO_COPIES || total > AUTO_STORAGE) {
            self.admission.deferred.store(true, Ordering::Relaxed);
            return Ok(None);
        }
        Ok(Some(Zeroizing::new(Vec::with_capacity(self.size as usize))))
    }

    pub(super) fn publish(
        &self,
        id: IncomingKey,
        row: RowId,
        data: Zeroizing<Vec<u8>>,
    ) -> Result<(u32, u32)> {
        if data.len() as u64 != self.size {
            return Err(FileProblem::Preview);
        }
        #[cfg(target_os = "macos")]
        let started = Instant::now();
        // The transfer already owns its slot. Decoder contention here
        // prevents saving this copy and leaves the next offer eligible.
        let picture = (self.decoder)(self.kind, &data).map_err(|why| match why {
            FileProblem::Busy => FileProblem::Write,
            other => other,
        })?;
        let extent = (picture.width, picture.height);
        drop(picture);
        let (path, binding) = self.storage.location(id, row, &self.name, self.size)?;
        if path.try_exists().map_err(|_| FileProblem::Write)? {
            return Err(FileProblem::Write);
        }
        #[cfg(target_os = "macos")]
        {
            let sealed = vault::seal(&self.storage.key, &binding, data).map_err(disk)?;
            // Leave time for the sync and history commit during shutdown.
            // A slow decode consumes the same budget as opening the file.
            let last_open = started + super::FILE_DRAIN - Duration::from_millis(250);
            let deadline = (Instant::now() + Duration::from_secs(3)).min(last_open);
            retain(&path, sealed, deadline)?;
        }
        #[cfg(not(target_os = "macos"))]
        vault::write(&path, &self.storage.key, &binding, data).map_err(disk)?;
        Ok(extent)
    }
}

/// Only the media writer waits. Keep the encrypted bytes off disk until
/// both the temporary file and the directory can be opened.
#[cfg(target_os = "macos")]
fn retain(path: &Path, sealed: vault::Sealed, deadline: Instant) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let folder = path.parent().ok_or(FileProblem::Write)?;
    let temp = folder.join(format!(
        ".{}.tmp",
        vault::hex(&vault::random::<16>().map_err(disk)?)
    ));
    let original = folder.symlink_metadata().map_err(|_| FileProblem::Write)?;
    let same = |meta: &fs::Metadata| {
        meta.is_dir()
            && meta.mode() & 0o077 == 0
            && (meta.dev(), meta.ino()) == (original.dev(), original.ino())
    };
    let unchanged = || folder.symlink_metadata().is_ok_and(|meta| same(&meta));
    let open = || {
        let directory = super::save::open_directory(folder)?;
        if !directory.metadata().is_ok_and(|meta| same(&meta)) || !unchanged() {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        let file = fs::File::options()
            .write(true)
            .mode(0o600)
            .create_new(true)
            .open(&temp)?;
        Ok((directory, file))
    };
    let (directory, file) = loop {
        match open() {
            Ok(pair) => break pair,
            Err(error) if super::save::descriptor_limit(&error) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(FileProblem::Write);
                }
                std::thread::sleep(left.min(Duration::from_millis(100)));
                if Instant::now() >= deadline {
                    return Err(FileProblem::Write);
                }
            }
            Err(error) => return Err(disk(vault::disk(error))),
        }
    };
    let current = || unchanged() && super::save::same_file(&file, &temp);
    if !current() {
        return Err(FileProblem::Write);
    }
    let written = sealed.write_to(&file);
    if !current() {
        return Err(FileProblem::Write);
    }
    // Never replace a copy created while the writer was waiting.
    let published = written.and_then(|()| fs::hard_link(&temp, path));
    fs::remove_file(&temp).map_err(|_| FileProblem::Write)?;
    published
        .and_then(|()| directory.sync_all())
        .map_err(|err| disk(vault::disk(err)))?;
    if !unchanged() || !super::save::same_file(&file, path) {
        return Err(FileProblem::Write);
    }
    Ok(())
}

impl Storage {
    fn location(
        &self,
        id: IncomingKey,
        row: RowId,
        name: &FileName,
        size: u64,
    ) -> Result<(PathBuf, Vec<u8>)> {
        vault::private_directory(&self.dir, false).map_err(disk)?;
        let mut binding = b"damson/received-picture/v1".to_vec();
        binding.extend_from_slice(&id.sender.0.to_be_bytes());
        binding.extend_from_slice(&id.message.to_be_bytes());
        binding.extend_from_slice(&row.0.to_be_bytes());
        binding.extend_from_slice(&size.to_be_bytes());
        binding.extend_from_slice(name.as_str().as_bytes());
        let path = self.dir.join(vault::hex(&id.message.to_be_bytes()));
        Ok((path, binding))
    }

    fn load(
        &self,
        id: IncomingKey,
        row: RowId,
        name: &FileName,
        size: u64,
    ) -> Result<Zeroizing<Vec<u8>>> {
        media_kind(name, size).ok_or(FileProblem::Preview)?;
        let (path, binding) = self.location(id, row, name, size)?;
        let data = vault::read(&path, &self.key, &binding, size as usize + vault::OVERHEAD)
            .map_err(|_| FileProblem::Read)?;
        if data.len() as u64 != size {
            return Err(FileProblem::Read);
        }
        Ok(data)
    }
}

fn export(root: &Path, folder: &Path, name: FileName, data: &[u8]) -> Result<String> {
    let folder = io::ordinary_folder(root, folder).ok_or(FileProblem::Folder)?;
    let random = vault::random().map_err(|_| FileProblem::Write)?;
    let mut writer =
        Saving::start(&folder, name, data.len() as u64, random).map_err(io::problem)?;
    for chunk in data.chunks(CHUNK_BYTES) {
        if let Err(why) = writer.write(chunk) {
            writer.stop().map_err(io::problem)?;
            return Err(io::problem(why));
        }
    }
    writer.finish().map_err(io::problem)
}

fn failure(chat: ChatId, row: RowId, exporting: bool, why: FileProblem) -> Tell {
    if exporting {
        Tell::Exported {
            chat,
            row,
            result: Err(why),
        }
    } else {
        Tell::Preview {
            chat,
            row,
            result: Err(why),
        }
    }
}

impl Worker<'_> {
    pub(in crate::runtime) fn play_clip(
        &mut self,
        chat: ChatId,
        row: RowId,
        play: u64,
        muted: bool,
    ) {
        self.clips.clear();
        let refuse = |why| {
            self.out.emit(Tell::Clip {
                play,
                state: ClipState::Failed(why),
            })
        };
        let Some(peer) = self
            .profile
            .friends()
            .get(chat.0 as usize)
            .filter(|f| f.bond.is_some())
            .map(|f| f.peer)
        else {
            return refuse(FileProblem::History);
        };
        let Ok((id, file)) = self.profile.history.retained_file(peer, row.0) else {
            return refuse(FileProblem::History);
        };
        if preview_kind(&file.name, file.size) != Some(MediaKind::Clip) {
            return refuse(FileProblem::Preview);
        }
        let storage = self.profile.pictures.store.clone();
        self.clips.open(
            chat,
            play,
            muted,
            Box::new(move || storage.load(id, row, &file.name, file.size)),
        );
        self.out.emit(Tell::Clip {
            play,
            state: ClipState::Opening,
        });
    }

    pub(in crate::runtime) fn read_picture(
        &mut self,
        chat: ChatId,
        row: RowId,
        folder: Option<PathBuf>,
    ) {
        let exporting = folder.is_some();
        let refuse = |why| self.out.emit(failure(chat, row, exporting, why));
        if self.profile.pictures.slot(exporting).is_some() {
            return refuse(FileProblem::Busy);
        }
        let Some(friend) = self
            .profile
            .friends()
            .get(chat.0 as usize)
            .filter(|f| f.bond.is_some())
        else {
            return refuse(FileProblem::History);
        };
        let peer = friend.peer;
        let Ok((id, file)) = self.profile.history.retained_file(peer, row.0) else {
            return refuse(FileProblem::History);
        };
        let Some(kind) = media_kind(&file.name, file.size) else {
            return refuse(FileProblem::Preview);
        };
        let store = self.profile.pictures.store.clone();
        let decoder = self.profile.pictures.decoder;
        let root = self.root.to_owned();
        let (tx, outcome) = mpsc::sync_channel(1);
        let job = std::thread::Builder::new().spawn(move || {
            let bytes = store.load(id, row, &file.name, file.size);
            let event = match folder {
                Some(folder) => Tell::Exported {
                    chat,
                    row,
                    result: bytes.and_then(|data| export(&root, &folder, file.name, &data)),
                },
                None => Tell::Preview {
                    chat,
                    row,
                    result: bytes.and_then(|data| decoder(kind, &data)),
                },
            };
            let _ = tx.send(event);
        });
        if job.is_err() {
            return refuse(FileProblem::Busy);
        }
        *self.profile.pictures.slot(exporting) = Some(ReadJob { chat, row, outcome });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::picture::Frame;
    use damson_core::PeerId;

    fn decode(_: MediaKind, data: &[u8]) -> Result<Picture> {
        assert_eq!(data, b"private");
        Ok(Picture {
            width: 1,
            height: 1,
            frames: vec![Frame {
                delay_ms: 0,
                rgba: vec![5, 6, 7, 255],
            }],
        })
    }

    impl Pictures {
        pub(in crate::runtime) fn keep_sample(
            &mut self,
            key: IncomingKey,
            row: RowId,
            name: FileName,
        ) {
            self.decoder = decode;
            let receive = self.receive(name, 7).unwrap();
            let mut bytes = receive.allocate(false).unwrap().unwrap();
            bytes.extend_from_slice(b"private");
            receive.publish(key, row, bytes).unwrap();
        }
    }

    fn folder() -> PathBuf {
        let path = std::env::temp_dir().join(vault::hex(&vault::random::<16>().unwrap()));
        vault::private_directory(&path, true).unwrap();
        path.canonicalize().unwrap()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn retaining_a_second_copy_never_overwrites_the_first() {
        let dir = folder();
        let key = Secret::new(vault::random().unwrap());
        let path = dir.join("copy");
        let encode =
            |bytes: &[u8]| vault::seal(&key, b"photo", Zeroizing::new(bytes.to_vec())).unwrap();
        retain(&path, encode(b"first"), Instant::now()).unwrap();
        let original = fs::read(&path).unwrap();
        let result = retain(&path, encode(b"second"), Instant::now());
        assert_eq!(result, Err(FileProblem::Write));
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(
            &vault::read(&path, &key, b"photo", 128).unwrap()[..],
            b"first"
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn retention_requires_a_private_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = folder();
        let key = Secret::new(vault::random().unwrap());
        let data = vault::seal(&key, b"photo", Zeroizing::new(b"first".to_vec())).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o750)).unwrap();
        let result = retain(&dir.join("copy"), data, Instant::now());
        assert_eq!(result, Err(FileProblem::Write));
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn encrypted_images_require_the_original_profile_contact_row_name_and_size() {
        let root = folder();
        let key = Secret::new(vault::random().unwrap());
        let id = IncomingKey {
            sender: PeerId(1),
            message: 4,
        };
        let row = RowId(3);
        let name = FileName::new("photo.png").unwrap();
        let mut library = Pictures::new(root.clone(), key.clone());
        library.decoder = decode;
        let receive = library.receive(name.clone(), 7).unwrap();
        let mut bytes = receive.allocate(false).unwrap().unwrap();
        bytes.extend_from_slice(b"private");
        assert_eq!(receive.publish(id, row, bytes).unwrap(), (1, 1));
        drop(receive);
        drop(library);

        let store = Pictures::new(root.clone(), key).store;
        let wrong = Pictures::new(root.clone(), Secret::new(vault::random().unwrap())).store;
        assert!(wrong.load(id, row, &name, 7).is_err());
        let other = IncomingKey {
            sender: PeerId(2),
            ..id
        };
        assert!(store.load(other, row, &name, 7).is_err());
        assert!(store.load(id, RowId(4), &name, 7).is_err());
        assert!(
            store
                .load(id, row, &FileName::new("other.png").unwrap(), 7)
                .is_err()
        );
        assert!(store.load(id, row, &name, 8).is_err());
        let data = store.load(id, row, &name, 7).unwrap();
        assert_eq!(data.as_slice(), b"private");
        assert_eq!(
            export(&root, &root, name.clone(), &data),
            Err(FileProblem::Folder)
        );
        let dest = folder();
        fs::write(dest.join(name.as_str()), b"original").unwrap();
        let copy = export(&root, &dest, name.clone(), &data).unwrap();
        assert_ne!(copy, name.as_str());
        assert_eq!(fs::read(dest.join(&copy)).unwrap(), b"private");
        assert_eq!(fs::read(dest.join(name.as_str())).unwrap(), b"original");
        let (path, _) = store.location(id, row, &name, 7).unwrap();
        let mut sealed = fs::read(&path).unwrap();
        sealed[0] ^= 1;
        fs::write(&path, sealed).unwrap();
        assert!(store.load(id, row, &name, 7).is_err());
        fs::remove_dir_all(dest).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deferring_an_automatic_offer_preserves_the_manual_receive_budget() {
        let root = folder();
        let name = FileName::new("photo.png").unwrap();
        let mut pics = Pictures::new(root.clone(), Secret::new(vault::random().unwrap()));
        vault::private_directory(&pics.store.dir, true).unwrap();
        fs::File::create(pics.store.dir.join("existing"))
            .unwrap()
            .set_len(AUTO_STORAGE)
            .unwrap();

        let maximum = crate::picture::MAX_INPUT as u64;
        let offer = pics.receive(name.clone(), maximum).unwrap();
        assert!(offer.allocate(true).unwrap().is_none());
        drop(offer);
        drop(pics.receive(name.clone(), maximum).unwrap());
        for _ in 1..MAX_RECEIVES {
            drop(pics.receive(name.clone(), 1).unwrap());
        }
        assert!(matches!(pics.receive(name, 1), Err(FileProblem::Busy)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn incoming_pictures_share_one_slot_and_bounded_admission_per_profile() {
        let root = folder();
        let name = FileName::new("large.png").unwrap();
        let mut pics = Pictures::new(root.clone(), Secret::new(vault::random().unwrap()));
        let maximum = crate::picture::MAX_INPUT as u64;
        assert!(!previewable(&name, maximum + 1));
        assert!(!previewable(&name, 0));
        assert!(!previewable(&FileName::new("image.exe").unwrap(), 9));
        let active = pics.receive(name.clone(), maximum).unwrap();
        assert!(matches!(
            pics.receive(name.clone(), 1),
            Err(FileProblem::Busy)
        ));
        drop(active);
        drop(pics.receive(name.clone(), maximum).unwrap());
        assert!(matches!(
            pics.receive(name.clone(), 1),
            Err(FileProblem::Busy)
        ));
        for admission in &mut pics.recent {
            Arc::get_mut(admission).unwrap().start -= WINDOW;
        }
        for _ in 0..MAX_RECEIVES {
            drop(pics.receive(name.clone(), 1).unwrap());
        }
        assert!(matches!(pics.receive(name, 1), Err(FileProblem::Busy)));
        fs::remove_dir_all(root).unwrap();
    }
}
