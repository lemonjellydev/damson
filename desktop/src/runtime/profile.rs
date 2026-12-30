//! A profile is a locked directory, an encrypted contact book and a separate history.
mod shortcuts;

use super::{
    keychain,
    vault::{self, Result, Secret, disk, hex, private_directory, random},
};
use crate::link::{
    Alerts, Appearance, Bond, ChatId, Downloads, KeyEntry, Layout, ManageProblem, Management,
    MediaSettings, Order, Problem, Profile, ProfileId,
    ProfileProblem::{self, *},
    Shares, note, same_name,
};
use aws_lc_rs::signature::{ML_DSA_65_SIGNING, PqdsaKeyPair};
use damson_core::{
    PeerId,
    sqlite::{EncryptedRecords, Error, SqliteHistory},
};
use damson_transport::{
    Identity,
    pairing::{Contact, valid_name},
};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const MAX_PROFILES: usize = 64;
pub(super) const MAX_FRIENDS: usize = 64;
const MAX_BOOK: usize = 2 * 1024 * 1024;
const MAX_DER: usize = 16 * 1024;
type Id = [u8; 32];
pub(super) type Store = SqliteHistory<EncryptedRecords>;

#[derive(Clone)]
pub(super) struct Friend {
    pub peer: PeerId,
    pub name: String,
    pub public: Vec<u8>,
    pub local: Secret,
    pub remote: Secret,
    pub route: Secret,
    pub verified: bool,
    /// None while a first pairing is waiting for mutual persistence.
    pub bond: Option<Bond>,
    nickname: Option<String>,
    /// Alerts about this friend are suppressed on this computer.
    pub muted: bool,
    pub favorite: bool,
    pub online_alert: bool,
    /// Stays with the history after the friendship ends.
    pub note: String,
}

/// A retained key can reuse its own history even if pairing was interrupted
/// before the contact became visible in the list.
pub(super) fn has_room_for(friends: &[Friend], public: &[u8]) -> bool {
    contacts(friends) < MAX_FRIENDS || friends.iter().any(|f| f.public == public)
}

/// Contacts that take one of the limited places in the profile.
pub(super) fn contacts(friends: &[Friend]) -> usize {
    friends.iter().filter(|f| !f.vacant()).count()
}

impl Friend {
    pub fn display(&self) -> &str {
        self.nickname.as_deref().unwrap_or(&self.name)
    }

    /// A current friend whose name or nickname looks like this one.
    pub fn is_called(&self, name: &str) -> bool {
        self.bond == Some(Bond::Friend)
            && (same_name(&self.name, name) || same_name(self.display(), name))
    }

    /// A dismissed pairing leaves an empty entry, because a ChatId is a position in
    /// this list. It is never saved, and the next new contact takes its place.
    pub fn vacant(&self) -> bool {
        self.public.is_empty()
    }

    pub fn can_connect(&self) -> bool {
        !self.vacant() && matches!(self.bond, None | Some(Bond::Friend))
    }

    fn flags(&self, preserve_verification: bool) -> u8 {
        let state = match self.bond {
            None => 0,
            Some(Bond::Friend) => 2,
            Some(Bond::Removed) => 4,
            Some(Bond::Blocked) => 8,
        };
        state
            | u8::from(preserve_verification && self.verified)
            | (u8::from(self.nickname.is_some()) << 4)
            | (u8::from(self.muted) << 5)
            | (u8::from(self.favorite) << 6)
            | (u8::from(self.online_alert) << 7)
    }

    /// Whether earlier versions can't keep something about this contact.
    fn recent(&self) -> bool {
        self.muted || self.favorite || self.online_alert || !self.note.is_empty()
    }
}

struct Book {
    appearance: Appearance,
    status: String,
    keys: Vec<KeyEntry>,
    media: MediaSettings,
    alerts: Alerts,
    shares: Shares,
    name: String,
    signing: Zeroizing<Vec<u8>>,
    history: Secret,
    friends: Vec<Friend>,
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (part, rest) = self.0.split_at_checked(len).ok_or(IncompleteHistory)?;
        self.0 = rest;
        Ok(part)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| IncompleteHistory)
    }
    fn number(&mut self) -> Result<usize> {
        Ok(u16::from_be_bytes(self.array()?) as usize)
    }
    fn field(&mut self) -> Result<&'a [u8]> {
        let n = self.number()?;
        if !(1..=MAX_DER).contains(&n) {
            return Err(IncompleteHistory);
        }
        self.take(n)
    }
    fn name(&mut self) -> Result<String> {
        let name = std::str::from_utf8(self.field()?).map_err(|_| IncompleteHistory)?;
        if !valid_name(name) {
            return Err(IncompleteHistory);
        }
        Ok(name.to_owned())
    }
}

fn field(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    if !(1..=MAX_DER).contains(&bytes.len()) {
        return Err(IncompleteHistory);
    }
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

impl Book {
    fn encode(&self, preserve_verification: bool) -> Result<Zeroizing<Vec<u8>>> {
        let mut buf = Zeroizing::new(Vec::with_capacity(
            MAX_DER + 256 + self.friends.len() * (MAX_DER + 1400),
        ));
        // Older clients must not interpret a retired contact as a pending
        // pairing. Upgrade only when the new fields are actually needed.
        let friends = || self.friends.iter().filter(|f| !f.vacant());
        let custom_media = self.media != MediaSettings::default();
        let recent = !self.media.smileys
            || self.alerts != Alerts::default()
            || self.shares != Shares::default()
            || self.appearance.order != Order::default()
            || friends().any(Friend::recent);
        let extended = custom_media
            || recent
            || !self.keys.is_empty()
            || !self.status.is_empty()
            || friends().any(|f| f.nickname.is_some() || !f.can_connect());
        if !extended && self.appearance == Appearance::default() {
            buf.push(1);
        } else {
            let a = self.appearance;
            let flags = u8::from(a.dark)
                | (u8::from(a.compact) << 1)
                | (u8::from(a.layout == Layout::Shelf) << 2);
            let version = if recent {
                7
            } else if custom_media {
                6
            } else if !self.keys.is_empty() {
                5
            } else if !self.status.is_empty() {
                4
            } else if extended {
                3
            } else {
                2
            };
            buf.extend_from_slice(&[version, flags]);
            buf.extend_from_slice(&a.zoom.to_be_bytes());
            if version >= 4 {
                if !damson_core::frame::valid_status(&self.status) {
                    return Err(IncompleteHistory);
                }
                // Version 5 also supports a keybinding without a status.
                buf.extend_from_slice(&(self.status.len() as u16).to_be_bytes());
                buf.extend_from_slice(self.status.as_bytes());
            }
            if version >= 6 {
                let downloads = match self.media.downloads {
                    Downloads::Never => 0,
                    Downloads::Images => 1,
                    Downloads::All => 2,
                };
                buf.push(
                    downloads
                        | (u8::from(self.media.autoplay_gifs) << 2)
                        | (u8::from(!self.keys.is_empty()) << 3),
                );
            }
            if version == 7 {
                buf.push(
                    u8::from(self.alerts.quiet)
                        | (u8::from(self.alerts.banners) << 1)
                        | (u8::from(self.alerts.sounds) << 2)
                        | (u8::from(self.alerts.previews) << 3)
                        | (u8::from(!self.shares.picture) << 4)
                        | (u8::from(!self.shares.status) << 5)
                        | (match a.order {
                            Order::Newest => 0,
                            Order::Connected => 1,
                            Order::Name => 2,
                        } << 6),
                );
                buf.push(
                    u8::from(!self.shares.typing)
                        | (u8::from(self.shares.read) << 1)
                        | (u8::from(!self.media.smileys) << 2),
                );
            }
            if !self.keys.is_empty() {
                shortcuts::write(&mut buf, &self.keys)?;
            }
        }
        field(&mut buf, self.name.as_bytes())?;
        field(&mut buf, &self.signing)?;
        buf.extend_from_slice(&self.history[..]);
        buf.extend_from_slice(&(contacts(&self.friends) as u16).to_be_bytes());
        for f in friends() {
            buf.extend_from_slice(&f.peer.0.to_be_bytes());
            field(&mut buf, f.name.as_bytes())?;
            field(&mut buf, &f.public)?;
            let flags = f.flags(preserve_verification);
            if extended {
                buf.push(flags);
                if let Some(label) = &f.nickname {
                    field(&mut buf, label.as_bytes())?;
                }
            }
            if recent {
                buf.extend_from_slice(&(f.note.len() as u16).to_be_bytes());
                buf.extend_from_slice(f.note.as_bytes());
            }
            // Removed and blocked contacts retain only public identity,
            // display labels and the stable key for their local history.
            if f.can_connect() {
                for secret in [&f.local, &f.remote, &f.route] {
                    buf.extend_from_slice(&secret[..]);
                }
            }
            if !extended {
                buf.push(flags);
            }
        }
        Ok(buf)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader(bytes);
        let [version] = r.array()?;
        let mut appearance = match version {
            1 => Appearance::default(),
            2..=7 => {
                let [flags] = r.array()?;
                if flags & !7 != 0 {
                    return Err(IncompleteHistory);
                }
                Appearance {
                    dark: flags & 1 != 0,
                    compact: flags & 2 != 0,
                    layout: if flags & 4 == 0 {
                        Layout::List
                    } else {
                        Layout::Shelf
                    },
                    zoom: u16::from_be_bytes(r.array()?),
                    order: Order::default(),
                }
                .normalized()
            }
            _ => return Err(NewerHistory),
        };
        let status = if version >= 4 {
            let len = r.number()?;
            if version == 4 && len == 0 {
                return Err(IncompleteHistory);
            }
            let value = std::str::from_utf8(r.take(len)?).map_err(|_| IncompleteHistory)?;
            if !damson_core::frame::valid_status(value) {
                return Err(IncompleteHistory);
            }
            value.to_owned()
        } else {
            String::new()
        };
        let mut media = MediaSettings::default();
        let mut has_keys = version == 5;
        if version >= 6 {
            let [flags] = r.array()?;
            if flags & !15 != 0 {
                return Err(IncompleteHistory);
            }
            media.autoplay_gifs = flags & 4 != 0;
            has_keys = flags & 8 != 0;
            media.downloads = match flags & 3 {
                0 => Downloads::Never,
                1 => Downloads::Images,
                2 => Downloads::All,
                _ => return Err(IncompleteHistory),
            };
        }
        let mut alerts = Alerts::default();
        let mut shares = Shares::default();
        if version == 7 {
            let [flags, social] = r.array()?;
            if social & !7 != 0 {
                return Err(IncompleteHistory);
            }
            media.smileys = social & 4 == 0;
            appearance.order = match flags >> 6 {
                0 => Order::Newest,
                1 => Order::Connected,
                2 => Order::Name,
                _ => return Err(IncompleteHistory),
            };
            alerts = Alerts {
                quiet: flags & 1 != 0,
                banners: flags & 2 != 0,
                sounds: flags & 4 != 0,
                previews: flags & 8 != 0,
            };
            shares = Shares {
                picture: flags & 16 == 0,
                status: flags & 32 == 0,
                typing: social & 1 == 0,
                read: social & 2 != 0,
            };
        }
        let keys = if has_keys {
            shortcuts::read(&mut r)?
        } else {
            Vec::new()
        };
        let name = r.name()?;
        let signing = Zeroizing::new(r.field()?.to_vec());
        let history = Zeroizing::new(r.array()?);
        let count = r.number()?;
        if count > MAX_FRIENDS {
            return Err(IncompleteHistory);
        }
        let mut friends = Vec::with_capacity(count);
        for _ in 0..count {
            let peer = PeerId(u128::from_be_bytes(r.array()?));
            let name = r.name()?;
            let public = r.field()?.to_vec();
            let mut flags = if version >= 3 { r.array::<1>()?[0] } else { 0 };
            let nickname = if flags & 16 != 0 {
                Some(r.name()?)
            } else {
                None
            };
            let note = if version == 7 {
                let len = r.number()?;
                let text = std::str::from_utf8(r.take(len)?).map_err(|_| IncompleteHistory)?;
                note(text).filter(|n| n == text).ok_or(IncompleteHistory)?
            } else {
                String::new()
            };
            let mut secret = || {
                if flags & (4 | 8) == 0 {
                    r.array().map(Zeroizing::new)
                } else {
                    Ok(Zeroizing::new([0; 32]))
                }
            };
            let local = secret()?;
            let remote = secret()?;
            let route = secret()?;
            if version < 3 {
                flags = r.array::<1>()?[0];
                if !matches!(flags, 0 | 2 | 3) {
                    return Err(IncompleteHistory);
                }
            }
            // Only a friend has these choices. Earlier versions never set the bits.
            let choices = flags & (32 | 64 | 128);
            if choices != 0 && (version < 7 || flags & 2 == 0) {
                return Err(IncompleteHistory);
            }
            let bond = match flags & !(16 | choices) {
                0 if nickname.is_none() => None,
                2 | 3 => Some(Bond::Friend),
                4 => Some(Bond::Removed),
                8 => Some(Bond::Blocked),
                _ => return Err(IncompleteHistory),
            };
            if friends
                .iter()
                .any(|f: &Friend| f.peer == peer || f.public == public)
            {
                return Err(IncompleteHistory);
            }
            friends.push(Friend {
                peer,
                name,
                public,
                local,
                remote,
                route,
                verified: flags & 1 != 0,
                bond,
                nickname,
                muted: flags & 32 != 0,
                favorite: flags & 64 != 0,
                online_alert: flags & 128 != 0,
                note,
            });
        }
        if !r.0.is_empty() {
            return Err(IncompleteHistory);
        }
        Ok(Self {
            appearance,
            status,
            keys,
            media,
            alerts,
            shares,
            name,
            signing,
            history,
            friends,
        })
    }
}

pub(super) struct Catalog {
    pub root: PathBuf,
    ids: Vec<Id>,
}

fn location(root: &Path, id: &Id) -> PathBuf {
    root.join(std::str::from_utf8(id).expect("ASCII profile identifier"))
}

fn read_book(dir: &Path, id: &Id, key: &Secret) -> Result<Book> {
    private_directory(dir, false)?;
    let bytes = vault::read(&dir.join("profile"), key, id, MAX_BOOK)?;
    Book::decode(&bytes)
}

#[cfg(windows)]
pub(super) fn lock(dir: &Path) -> Result<File> {
    private_directory(dir, false)?;
    super::win32::lock(dir)
}

#[cfg(not(windows))]
pub(super) fn lock(dir: &Path) -> Result<File> {
    private_directory(dir, false)?;
    let file = File::open(dir).map_err(disk)?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => InUse,
        std::fs::TryLockError::Error(e) => disk(e),
    })?;
    Ok(file)
}

// Never follow a redirected directory while discovering profiles. A failed
// probe is different from an empty directory. Keep an unreadable candidate
// in the list and let the normal profile checks report its own error.
fn profile_candidate(entry: &fs::DirEntry) -> bool {
    use std::io::ErrorKind::NotFound;
    let Ok(meta) = entry.metadata() else {
        return true;
    };
    if !meta.is_dir() {
        return false;
    }
    #[cfg(windows)]
    if !super::win32::ordinary(&meta) {
        return false;
    }
    let dir = entry.path();
    if !matches!(dir.join("profile").symlink_metadata(), Err(e) if e.kind() == NotFound) {
        return true;
    }
    let history = dir.join("history");
    match history.symlink_metadata() {
        Err(e) => return e.kind() != NotFound,
        Ok(meta) if !meta.is_dir() => return true,
        #[cfg(windows)]
        Ok(meta) if !super::win32::ordinary(&meta) => return true,
        Ok(_) => {}
    }
    !matches!(history.join("history.sqlite").symlink_metadata(), Err(e) if e.kind() == NotFound)
}

impl Catalog {
    pub fn load(root: PathBuf) -> Result<Self> {
        if !root.is_absolute() {
            return Err(StorageUnavailable);
        }
        fs::create_dir_all(root.parent().ok_or(StorageUnavailable)?).map_err(disk)?;
        if !root.try_exists().map_err(disk)? {
            private_directory(&root, true).or_else(|_| private_directory(&root, false))?;
        }
        private_directory(&root, false)?;
        let mut ids = Vec::new();
        for entry in fs::read_dir(&root).map_err(disk)? {
            let entry = entry.map_err(disk)?;
            let Ok(id) = Id::try_from(entry.file_name().as_encoded_bytes()) else {
                continue;
            };
            if id
                .iter()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                if !profile_candidate(&entry) {
                    continue;
                }
                if ids.len() >= MAX_PROFILES {
                    return Err(StorageUnavailable);
                }
                ids.push(id);
            }
        }
        ids.sort();
        Ok(Self { root, ids })
    }

    // Each Keychain read can prompt independently. The picker may inspect
    // directory metadata, but only opening the selected profile may read its key.
    #[cfg(target_os = "macos")]
    pub fn list(&self) -> Vec<Profile> {
        let mut entries: Vec<_> = self
            .ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                let created = location(&self.root, id)
                    .symlink_metadata()
                    .ok()
                    .filter(|m| m.is_dir())
                    .and_then(|m| m.created().ok());
                (ProfileId(index as u64), created)
            })
            .collect();
        // Keep the catalog ID paired with the directory when changing display order.
        entries.sort_by_key(|(_, created)| (created.is_none(), *created));
        entries
            .into_iter()
            .enumerate()
            .map(|(index, (id, created))| {
                let number = index + 1;
                let date = created
                    .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                    .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
                    .and_then(|at| crate::clock::Moment::new(&chrono::Local, at));
                let name = match date {
                    Some(at) => format!("Profile {number} · {}", at.profile_date()),
                    None => format!("Profile {number}"),
                };
                Profile { id, name }
            })
            .collect()
    }

    #[cfg(not(target_os = "macos"))]
    pub fn list(&self) -> Vec<Profile> {
        self.ids
            .iter()
            .enumerate()
            .map(|(i, id)| {
                let dir = location(&self.root, id);
                let name = private_directory(&dir, false)
                    .and_then(|_| keychain::load(&dir, id))
                    .and_then(|key| read_book(&dir, id, &key))
                    .map(|book| book.name)
                    .unwrap_or_else(|_| format!("Unavailable profile {}", i + 1));
                Profile {
                    id: ProfileId(i as u64),
                    name,
                }
            })
            .collect()
    }

    pub fn open(&self, id: ProfileId) -> Result<Opened> {
        let account = *self.ids.get(id.0 as usize).ok_or(StorageUnavailable)?;
        let dir = location(&self.root, &account);
        let guard = lock(&dir)?;
        let key = keychain::load(&dir, &account)?;
        let book = read_book(&dir, &account, &key)?;
        Opened::start(account, dir, guard, key, book, false)
    }

    pub fn create(&mut self, name: &str) -> Result<(ProfileId, Opened)> {
        if !valid_name(name) || same_name(name, "") {
            return Err(NameNotValid);
        }
        if self.ids.len() >= MAX_PROFILES {
            return Err(StorageUnavailable);
        }
        let account: Id = hex(&random::<16>()?)
            .as_bytes()
            .try_into()
            .map_err(|_| KeysUnavailable)?;
        let key = Zeroizing::new(random()?);
        let signing = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
            .and_then(|pair| pair.to_pkcs8v1())
            .map_err(|_| KeysUnavailable)?;
        let book = Book {
            appearance: Appearance::default(),
            status: String::new(),
            keys: Vec::new(),
            media: MediaSettings::default(),
            alerts: Alerts::default(),
            shares: Shares::default(),
            name: name.to_owned(),
            signing: Zeroizing::new(signing.as_ref().to_vec()),
            history: Zeroizing::new(random()?),
            friends: Vec::new(),
        };
        let dir = location(&self.root, &account);
        private_directory(&dir, true)?;
        let guard = lock(&dir)?;
        // Refusing key storage must not leave a phantom profile or database.
        if let Err(e) = keychain::store(&dir, &account, &key) {
            drop(guard);
            #[cfg(windows)]
            let _ = fs::remove_file(dir.join("lock"));
            let _ = fs::remove_dir(&dir);
            return Err(e);
        }
        let opened = match Opened::start(account, dir.clone(), guard, key, book, true) {
            Ok(opened) => opened,
            Err(e) => {
                let _cleanup = keychain::remove(&dir, &account);
                return Err(e);
            }
        };
        if let Err(e) = opened.save() {
            // A directory sync can fail after publication. Keep the key
            // unless absence of the encrypted file is certain.
            if matches!(opened.dir.join("profile").try_exists(), Ok(false)) {
                keychain::remove(&dir, &account)?;
            }
            return Err(e);
        }
        #[cfg(not(windows))]
        File::open(&self.root)
            .and_then(|dir| dir.sync_all())
            .map_err(disk)?;
        let id = ProfileId(self.ids.len() as u64);
        self.ids.push(account);
        Ok((id, opened))
    }
}
pub(super) struct Opened {
    account: Id,
    dir: PathBuf,
    key: Secret,
    book: Book,
    pub identity: Identity,
    pub history: Store,
    pub pictures: super::files::Pictures,
    trust_retry: Option<Instant>,
    _guard: File,
}

fn profile_error(e: Error) -> ProfileProblem {
    match e {
        Error::OlderSchema => OlderHistory,
        Error::NewerSchema => NewerHistory,
        Error::IncompleteStore | Error::WrongProfile | Error::InvalidStore => IncompleteHistory,
        Error::Unavailable => KeysUnavailable,
        e if e.disk_full() => DiskFull,
        _ => StorageUnavailable,
    }
}

impl Opened {
    fn start(
        account: Id,
        dir: PathBuf,
        guard: File,
        key: Secret,
        book: Book,
        create: bool,
    ) -> Result<Self> {
        let identity =
            Identity::from_pkcs8(&book.signing, &book.name).map_err(|_| IncompleteHistory)?;
        if book
            .friends
            .iter()
            .any(|f| f.public == identity.public_key())
        {
            return Err(IncompleteHistory);
        }
        let cipher = EncryptedRecords::new(&book.history).map_err(|_| KeysUnavailable)?;
        let path = dir.join("history");
        let history = if create {
            Store::create(&path, cipher)
        } else {
            private_directory(&path, false).map_err(|_| IncompleteHistory)?;
            #[cfg(windows)]
            super::win32::check_history(&path)?;
            Store::open(&path, cipher)
        }
        .map_err(profile_error)?;
        let mut opened = Self {
            trust_retry: None,
            pictures: super::files::Pictures::new(dir.clone(), key.clone()),
            account,
            dir,
            key,
            book,
            identity,
            history,
            _guard: guard,
        };
        // A crash or failed write must never restore a verification that
        // was cleared during this session. Keep the durable state conservative
        // until all commands have finished and the profile closes cleanly.
        if opened.friends().iter().any(|f| f.verified) && opened.save().is_err() {
            // A profile write failure must not make readable history inaccessible.
            // Suppress trust and defer comparisons until the reset is durable.
            for f in &mut opened.book.friends {
                f.verified = false;
            }
            opened.trust_retry = Some(Instant::now() + Duration::from_secs(1));
        }
        Ok(opened)
    }
    fn save(&self) -> Result<()> {
        self.persist(false)
    }

    fn save_change(&self, replaced: &mut bool) -> Result<()> {
        vault::replace(
            &self.dir.join("profile"),
            &self.key,
            &self.account,
            self.book.encode(false)?,
            replaced,
        )
    }
    pub fn retry_trust_reset(&mut self) -> bool {
        if self.trust_retry.is_some_and(|time| time <= Instant::now()) {
            self.trust_retry = self
                .save()
                .err()
                .map(|_| Instant::now() + Duration::from_secs(1));
        }
        self.trust_retry.is_some()
    }
    pub fn close(&self) -> Result<()> {
        if self.trust_retry.is_some() {
            return self.save();
        }
        if self.friends().iter().any(|f| f.verified) {
            self.persist(true)?;
        }
        Ok(())
    }
    fn persist(&self, closing: bool) -> Result<()> {
        vault::write(
            &self.dir.join("profile"),
            &self.key,
            &self.account,
            self.book.encode(closing)?,
        )
    }
    pub fn appearance(&self) -> Appearance {
        self.book.appearance
    }

    pub fn status(&self) -> &str {
        &self.book.status
    }

    pub fn set_status(
        &mut self,
        value: String,
    ) -> std::result::Result<String, crate::link::StatusProblem> {
        use crate::link::StatusProblem;
        if !damson_core::frame::valid_status(&value) {
            return Err(StatusProblem::Invalid);
        }
        let previous = std::mem::replace(&mut self.book.status, value);
        // Keep advertising the last confirmed value after a failed write,
        // including a directory sync failure after atomic replacement.
        if let Err(why) = self.save() {
            self.book.status = previous;
            return Err(StatusProblem::Storage(why));
        }
        Ok(self.book.status.clone())
    }

    pub fn media_settings(&self) -> MediaSettings {
        self.book.media
    }

    pub fn set_media(&mut self, value: MediaSettings) -> Result<()> {
        self.book.media = value;
        if let Err(why) = self.save() {
            // A failed preference change never enables automatic downloads.
            self.book.media.downloads = Downloads::Never;
            return Err(why);
        }
        Ok(())
    }

    pub fn alerts(&self) -> Alerts {
        self.book.alerts
    }

    pub fn set_alerts(&mut self, value: Alerts) -> Result<()> {
        let previous = std::mem::replace(&mut self.book.alerts, value);
        if let Err(why) = self.save() {
            self.book.alerts = previous;
            return Err(why);
        }
        Ok(())
    }

    pub fn shares(&self) -> Shares {
        self.book.shares
    }

    pub fn set_shares(&mut self, value: Shares) -> Result<()> {
        let previous = std::mem::replace(&mut self.book.shares, value);
        if let Err(why) = self.save() {
            // Show no more than was allowed before and after the change.
            self.book.shares = Shares {
                picture: previous.picture && value.picture,
                status: previous.status && value.status,
                typing: previous.typing && value.typing,
                read: previous.read && value.read,
            };
            return Err(why);
        }
        Ok(())
    }

    /// The bio as friends see it.
    pub fn shown_status(&self) -> &str {
        if self.book.shares.status {
            &self.book.status
        } else {
            ""
        }
    }

    pub fn name(&self) -> &str {
        &self.book.name
    }

    /// The key pair stays the same. Friends know this profile by it, not by the name.
    pub fn set_name(&mut self, value: &str) -> Result<String> {
        let name = value.trim();
        if !valid_name(name) || same_name(name, "") {
            return Err(NameNotValid);
        }
        let identity =
            Identity::from_pkcs8(&self.book.signing, name).map_err(|_| KeysUnavailable)?;
        let previous = std::mem::replace(&mut self.book.name, name.to_owned());
        if let Err(why) = self.save() {
            self.book.name = previous;
            return Err(why);
        }
        self.identity = identity;
        Ok(self.book.name.clone())
    }

    /// Take over the name that a friend uses now. A local nickname stays.
    /// Nobody can take a name that shows nothing, or that of another friend.
    /// If the write fails, the next one of this file includes it.
    pub fn adopt_name(&mut self, id: ChatId, name: &str) -> bool {
        let index = id.0 as usize;
        if self.book.friends[index].name == name || !valid_name(name) || same_name(name, "") {
            return false;
        }
        let mut others = self.book.friends.iter().enumerate();
        if others.any(|(i, other)| i != index && other.is_called(name)) {
            return false;
        }
        let friend = &mut self.book.friends[index];
        name.clone_into(&mut friend.name);
        let _ = self.save();
        true
    }

    pub(super) fn portrait_key(&self) -> Secret {
        self.key.clone()
    }

    pub fn keys(&self) -> &[KeyEntry] {
        &self.book.keys
    }

    pub fn set_keys(&mut self, value: Vec<KeyEntry>) -> Result<()> {
        if !shortcuts::valid(&value) {
            return Err(InvalidKeybindings);
        }
        let previous = std::mem::replace(&mut self.book.keys, value);
        if let Err(why) = self.save() {
            self.book.keys = previous;
            return Err(why);
        }
        Ok(())
    }

    pub fn set_appearance(&mut self, value: Appearance) -> Result<()> {
        let previous = self.book.appearance;
        self.book.appearance = value.normalized();
        // A failed directory sync can follow a successful replacement. Reapply
        // the requested settings even if they match the last confirmed state.
        if let Err(e) = self.save() {
            self.book.appearance = previous;
            return Err(e);
        }
        Ok(())
    }

    pub fn profile(&self, id: ProfileId) -> Profile {
        Profile {
            id,
            name: self.book.name.clone(),
        }
    }
    pub(super) fn relay_list(&self, limit: usize) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let path = self.dir.join("relay-list");
        if !path.try_exists().map_err(disk)? {
            return Ok(None);
        }
        let bytes = vault::read(
            &path,
            &self.key,
            b"damson/relay-list/1",
            limit + vault::OVERHEAD,
        )?;
        Ok(Some(bytes))
    }

    pub(super) fn store_relay_list(&self, signed: &[u8]) -> Result<()> {
        vault::replace(
            &self.dir.join("relay-list"),
            &self.key,
            b"damson/relay-list/1",
            Zeroizing::new(signed.to_vec()),
            &mut false,
        )
    }

    pub fn directory(&self) -> &Path {
        &self.dir
    }
    pub fn friends(&self) -> &[Friend] {
        &self.book.friends
    }
    pub fn friend(&self, id: ChatId) -> &Friend {
        &self.book.friends[id.0 as usize]
    }
    pub fn manage(
        &mut self,
        chat: ChatId,
        change: Management,
    ) -> std::result::Result<(), ManageProblem> {
        let index = usize::try_from(chat.0).map_err(|_| ManageProblem::NotAllowed)?;
        let original = self.friends().get(index).ok_or(ManageProblem::NotAllowed)?;
        let mut next = original.clone();
        let state = original.bond.ok_or(ManageProblem::NotAllowed)?;
        match change {
            Management::Rename(label) if state == Bond::Friend => {
                let name = label.trim();
                if !name.is_empty() && !valid_name(name) {
                    return Err(ManageProblem::NameNotValid);
                }
                next.nickname = (!name.is_empty() && name != next.name).then(|| name.to_owned());
            }
            Management::Remove if state == Bond::Friend => next.bond = Some(Bond::Removed),
            Management::Block if state != Bond::Blocked => next.bond = Some(Bond::Blocked),
            Management::Unblock if state == Bond::Blocked => next.bond = Some(Bond::Removed),
            Management::Mute(on) if state == Bond::Friend => next.muted = on,
            Management::Favorite(on) if state == Bond::Friend => next.favorite = on,
            Management::OnlineAlert(on) if state == Bond::Friend => next.online_alert = on,
            Management::Note(text) => {
                next.note = note(&text).ok_or(ManageProblem::NoteNotValid)?;
            }
            _ => return Err(ManageProblem::NotAllowed),
        }
        if !next.can_connect() {
            next.verified = false;
            (next.muted, next.favorite, next.online_alert) = (false, false, false);
            next.local.fill(0);
            next.remote.fill(0);
            next.route.fill(0);
        }
        let previous = std::mem::replace(&mut self.book.friends[index], next);
        let mut replaced = false;
        if let Err(e) = self.save_change(&mut replaced) {
            // A directory sync can fail after installation. Keep the new
            // state in that case, especially a block, but report the error.
            if replaced {
                return Err(ManageProblem::DurabilityUnknown);
            }
            self.book.friends[index] = previous;
            return Err(ManageProblem::Storage(match e {
                DiskFull => Problem::DiskFull,
                KeysUnavailable => Problem::KeysUnavailable,
                _ => Problem::StorageUnavailable,
            }));
        }
        Ok(())
    }

    /// Drop a first pairing that was never confirmed. It has no chat or history.
    /// Returns the dropped contact and whether the change is known to be durable.
    pub fn dismiss(&mut self, id: ChatId) -> Result<(Friend, bool)> {
        let index = usize::try_from(id.0).map_err(|_| IncompleteHistory)?;
        let entry = self
            .book
            .friends
            .get_mut(index)
            .filter(|f| f.bond.is_none() && !f.vacant())
            .ok_or(IncompleteHistory)?;
        let empty = Friend {
            peer: entry.peer,
            name: String::new(),
            public: Vec::new(),
            local: Zeroizing::new([0; 32]),
            remote: Zeroizing::new([0; 32]),
            route: Zeroizing::new([0; 32]),
            verified: false,
            bond: None,
            nickname: None,
            muted: false,
            favorite: false,
            online_alert: false,
            note: String::new(),
        };
        let previous = std::mem::replace(entry, empty);
        let mut replaced = false;
        match self.save_change(&mut replaced) {
            Ok(()) => Ok((previous, true)),
            // The new file is in place. Only its directory entry may not be durable.
            Err(_) if replaced => Ok((previous, false)),
            Err(e) => {
                self.book.friends[index] = previous;
                Err(e)
            }
        }
    }

    pub fn stage(&mut self, contact: &Contact) -> Result<(ChatId, Option<Friend>)> {
        let public = contact.public_key();
        if self.identity.public_key() == public || !valid_name(contact.name()) {
            return Err(IncompleteHistory);
        }
        let existing = self.friends().iter().position(|f| f.public == public);
        let previous = existing.map(|i| &self.friends()[i]);
        if previous.is_some_and(|f| f.bond == Some(Bond::Blocked)) {
            return Err(IncompleteHistory);
        }
        let visible = previous.filter(|f| f.bond.is_some());
        let index = existing
            .or_else(|| self.friends().iter().position(Friend::vacant))
            .unwrap_or(self.friends().len());
        if index >= MAX_FRIENDS {
            return Err(StorageUnavailable);
        }
        let (local, remote, route) = contact.contact_secrets();
        let friend = Friend {
            peer: existing
                .map(|i| self.friends()[i].peer)
                .unwrap_or_else(|| contact.peer()),
            name: visible
                .map(|f| f.name.clone())
                .unwrap_or_else(|| contact.name().to_owned()),
            public: public.to_vec(),
            local: Zeroizing::new(*local),
            remote: Zeroizing::new(*remote),
            route: Zeroizing::new(*route),
            verified: false,
            bond: None,
            nickname: visible.and_then(|f| f.nickname.clone()),
            muted: visible.is_some_and(|f| f.muted),
            favorite: visible.is_some_and(|f| f.favorite),
            online_alert: visible.is_some_and(|f| f.online_alert),
            note: visible.map(|f| f.note.clone()).unwrap_or_default(),
        };
        if self
            .friends()
            .iter()
            .enumerate()
            .any(|(i, f)| i != index && f.peer == friend.peer)
        {
            return Err(IncompleteHistory);
        }
        // Explicit re-pairing with a known key keeps its local history.
        // Leave the original route active throughout the readiness exchange.
        if visible.is_some() {
            self.book.friends[index].verified = false;
            self.save()?;
            return Ok((ChatId(index as u64), Some(friend)));
        }
        let previous = if let Some(entry) = self.book.friends.get_mut(index) {
            Some(std::mem::replace(entry, friend))
        } else {
            self.book.friends.push(friend);
            None
        };
        let mut replaced = false;
        if let Err(e) = self.save_change(&mut replaced) {
            if replaced {
                return Err(e);
            }
            if let Some(old) = previous {
                self.book.friends[index] = old;
            } else {
                self.book.friends.pop();
            }
            return Err(e);
        }
        Ok((ChatId(index as u64), None))
    }
    pub fn activate(&mut self, id: ChatId, replacement: Option<Friend>) -> Result<()> {
        if self.friend(id).bond == Some(Bond::Blocked)
            || (self.friend(id).bond == Some(Bond::Removed) && replacement.is_none())
        {
            return Err(IncompleteHistory);
        }
        if let Some(mut friend) = replacement {
            let original = self.friend(id);
            if friend.public != original.public || friend.peer != original.peer {
                return Err(IncompleteHistory);
            }
            // Local choices may have changed during the readiness exchange.
            friend.nickname = original.nickname.clone();
            friend.muted = original.muted;
            friend.favorite = original.favorite;
            friend.online_alert = original.online_alert;
            friend.note = original.note.clone();
            friend.bond = Some(Bond::Friend);
            let old = std::mem::replace(&mut self.book.friends[id.0 as usize], friend);
            let mut replaced = false;
            if let Err(e) = self.save_change(&mut replaced) {
                if !replaced {
                    self.book.friends[id.0 as usize] = old;
                }
                return Err(e);
            }
            return Ok(());
        }
        if self.friend(id).bond == Some(Bond::Friend) {
            return Ok(());
        }
        self.book.friends[id.0 as usize].bond = Some(Bond::Friend);
        let mut replaced = false;
        if let Err(e) = self.save_change(&mut replaced) {
            if !replaced {
                self.book.friends[id.0 as usize].bond = None;
            }
            return Err(e);
        }
        Ok(())
    }
    pub fn verify(&mut self, id: ChatId, value: &str) -> Result<bool> {
        if self.friend(id).bond != Some(Bond::Friend) {
            return Err(IncompleteHistory);
        }
        if self.trust_retry.is_some() {
            self.save()?;
            self.trust_retry = None;
        }
        let f = &mut self.book.friends[id.0 as usize];
        let expected = Zeroizing::new(hex(&f.remote[..]));
        let matches = aws_lc_rs::constant_time::verify_slices_are_equal(
            value.as_bytes(),
            expected.as_bytes(),
        )
        .is_ok();
        f.verified = matches;
        // A mismatch is definitive. The file already carries no trust
        // while this profile is open, including when storage is now full.
        if !matches {
            return Ok(false);
        }
        if let Err(e) = self.save() {
            self.book.friends[id.0 as usize].verified = false;
            return Err(e);
        }
        Ok(matches)
    }
}

#[cfg(test)]
mod tests {
    mod capacity;
    mod outbox;
    use super::*;
    #[cfg(target_os = "macos")]
    #[test]
    fn locked_profiles_keep_their_catalog_ids_in_creation_order() {
        let root = std::env::temp_dir().join(hex(&random::<16>().unwrap()));
        private_directory(&root, true).unwrap();
        let first = [b'2'; 32];
        let second = [b'1'; 32];
        for id in [first, second] {
            let dir = location(&root, &id);
            private_directory(&dir, true).unwrap();
            fs::write(dir.join("profile"), b"locked").unwrap();
        }
        let catalog = Catalog::load(root.clone()).unwrap();
        let entries = catalog.list();
        assert_eq!(entries.len(), 2);
        let created = |id| {
            location(&root, &id)
                .symlink_metadata()
                .unwrap()
                .created()
                .unwrap()
        };
        let expected = if created(first) < created(second) {
            [first, second]
        } else {
            [second, first]
        };
        for (i, entry) in entries.iter().enumerate() {
            assert_eq!(catalog.ids[entry.id.0 as usize], expected[i]);
            assert!(entry.name.starts_with(&format!("Profile {} · ", i + 1)));
        }
        // A missing directory remains selectable so that open can report the error.
        let missing = location(&root, &second);
        fs::remove_file(missing.join("profile")).unwrap();
        fs::remove_dir(missing).unwrap();
        let after = catalog.list();
        assert_eq!(after[1].name, "Profile 2");
        assert_eq!(catalog.ids[after[1].id.0 as usize], second);
        assert!(matches!(catalog.open(after[1].id), Err(StorageUnavailable)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn one_damaged_directory_cannot_block_other_profiles() {
        let root = std::env::temp_dir().join(hex(&random::<16>().unwrap()));
        private_directory(&root, true).unwrap();
        let healthy = [b'1'; 32];
        let broken = [b'2'; 32];
        let empty = [b'3'; 32];
        for id in [healthy, broken, empty] {
            private_directory(&location(&root, &id), true).unwrap();
        }
        let book = location(&root, &healthy).join("profile");
        fs::write(&book, b"preserve").unwrap();
        let invalid = location(&root, &broken).join("history");
        fs::write(&invalid, b"unexpected file").unwrap();
        let catalog = Catalog::load(root.clone()).unwrap();
        assert_eq!(catalog.ids, [healthy, broken]);
        assert_eq!(fs::read(&book).unwrap(), b"preserve");
        assert_eq!(fs::read(&invalid).unwrap(), b"unexpected file");
        fs::remove_dir_all(root).unwrap();
    }

    fn friend(peer: u128) -> Friend {
        Friend {
            peer: PeerId(peer),
            name: String::from("Peer"),
            public: random::<32>().unwrap().to_vec(),
            local: Zeroizing::new(random().unwrap()),
            remote: Zeroizing::new(random().unwrap()),
            route: Zeroizing::new(random().unwrap()),
            verified: false,
            bond: None,
            nickname: None,
            muted: false,
            favorite: false,
            online_alert: false,
            note: String::new(),
        }
    }

    #[test]
    fn opening_history_cannot_hide_a_lost_message_or_restore_stale_trust() {
        use crate::link::{Ask, Problem, Tell};
        use crate::runtime::{Output, Talk, Worker};
        use damson_core::{IncomingKey, history::Key};
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(hex(&random::<16>().unwrap()));
        private_directory(&root, true).unwrap();
        let account: Id = hex(&random::<16>().unwrap()).as_bytes().try_into().unwrap();
        let dir = location(&root, &account);
        private_directory(&dir, true).unwrap();
        let signing = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
            .unwrap()
            .to_pkcs8v1()
            .unwrap();
        let mut f = friend(7);
        f.bond = Some(Bond::Friend);
        f.verified = true;
        let correct = hex(&f.remote[..]);
        let key = Zeroizing::new(random().unwrap());
        let book = Book {
            appearance: Appearance::default(),
            status: String::new(),
            keys: Vec::new(),
            media: MediaSettings::default(),
            alerts: Alerts::default(),
            shares: Shares::default(),
            name: "Local".into(),
            signing: Zeroizing::new(signing.as_ref().to_vec()),
            history: Zeroizing::new(random().unwrap()),
            friends: vec![f],
        };
        let first = Opened::start(
            account,
            dir.clone(),
            lock(&dir).unwrap(),
            key.clone(),
            book,
            true,
        )
        .unwrap();
        first.close().unwrap();
        drop(first);
        let book = read_book(&dir, &account, &key).unwrap();
        assert!(book.friends[0].verified);

        // A failed profile replacement must not block reading history.
        fs::rename(dir.join("profile"), dir.join("saved")).unwrap();
        fs::create_dir(dir.join("profile")).unwrap();
        let mut limited = Opened::start(
            account,
            dir.clone(),
            lock(&dir).unwrap(),
            key.clone(),
            book,
            false,
        )
        .unwrap();
        assert!(!limited.friend(ChatId(0)).verified);
        assert!(limited.trust_retry.is_some());
        assert!(limited.history.ordered_page(PeerId(7), None).is_ok());
        assert!(limited.verify(ChatId(0), &correct).is_err());
        fs::remove_dir(dir.join("profile")).unwrap();
        fs::rename(dir.join("saved"), dir.join("profile")).unwrap();
        limited.trust_retry = Some(Instant::now());
        assert!(!limited.retry_trust_reset());
        assert!(!read_book(&dir, &account, &key).unwrap().friends[0].verified);
        assert!(limited.verify(ChatId(0), &correct).unwrap());
        limited.close().unwrap();
        drop(limited);
        let book = read_book(&dir, &account, &key).unwrap();
        assert!(book.friends[0].verified);
        let opened = Opened::start(
            account,
            dir.clone(),
            lock(&dir).unwrap(),
            key.clone(),
            book,
            false,
        )
        .unwrap();
        let (events, rx) = std::sync::mpsc::sync_channel(32);
        let out = Output {
            audio: Default::default(),
            events,
            wake: Box::new(|| {}),
        };
        let mut worker = Worker {
            portraits: super::super::portraits::Portraits::none(),
            clips: Default::default(),
            access: Default::default(),
            media: None,
            incoming_id: 0,
            device_fault: false,
            draining: None,
            search: None,
            profile: opened,
            root: &root,
            out: &out,
            talks: vec![Talk::new()],
            online: true,
            offer: None,
            joining: None,
            commits: Default::default(),
            routes: None,
            registry: None,
            request_id: 0,
            turn: 0,
        };
        let chat = ChatId(0);
        let incoming = |message| {
            Key::Incoming(IncomingKey {
                sender: PeerId(7),
                message,
            })
        };
        worker.talks[0].missed(incoming(5), true);
        assert!(!worker.talks[0].resolves_failure(incoming(6), true));
        assert!(worker.talks[0].resolves_failure(incoming(5), false));
        worker.command(Ask::Open(chat));
        assert!(worker.talks[0].failed_receive.is_some());
        assert!(!worker.talks[0].resolves_failure(incoming(6), false));
        assert!(worker.talks[0].resolves_failure(incoming(6), true));
        assert!(
            !rx.try_iter()
                .any(|e| matches!(e, Tell::NotReceived { why: None, .. }))
        );

        worker.talks[0].missed(incoming(6), true);
        assert!(!worker.talks[0].resolves_failure(incoming(6), false));
        worker.command(Ask::Open(chat));
        assert!(worker.talks[0].resolves_failure(incoming(7), true));

        // Block metadata writes without altering the previously committed file.
        worker.profile.dir = dir.join("absent");
        worker.command(Ask::Verify {
            chat,
            value: correct,
        });
        assert!(rx.try_iter().any(|e| matches!(
            e,
            Tell::Verification {
                result: Err(Problem::StorageUnavailable),
                ..
            }
        )));
        worker.command(Ask::Verify {
            chat,
            value: "invalid".into(),
        });
        assert!(rx.try_iter().any(|e| matches!(
            e,
            Tell::Verification {
                result: Ok(false),
                ..
            }
        )));
        assert!(!worker.profile.friend(chat).verified);
        drop(worker);
        assert!(!read_book(&dir, &account, &key).unwrap().friends[0].verified);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn original_profiles_use_defaults_and_settings_have_strict_boundaries() {
        let mut book = Book {
            appearance: Appearance::default(),
            status: String::new(),
            keys: Vec::new(),
            media: MediaSettings::default(),
            alerts: Alerts::default(),
            shares: Shares::default(),
            name: "Local".into(),
            signing: Zeroizing::new(random::<32>().unwrap().to_vec()),
            history: Zeroizing::new(random().unwrap()),
            friends: vec![friend(3)],
        };
        let original = book.encode(false).unwrap();
        assert_eq!(original[0], 1);
        assert_eq!(
            Book::decode(&original).unwrap().appearance,
            Appearance::default()
        );
        for layout in [Layout::List, Layout::Shelf] {
            for dark in [false, true] {
                for compact in [false, true] {
                    for zoom in [100, 125, 150] {
                        book.appearance = Appearance {
                            dark,
                            layout,
                            compact,
                            zoom,
                            order: Order::Newest,
                        };
                        let bytes = book.encode(false).unwrap();
                        let restored = Book::decode(&bytes).unwrap();
                        assert_eq!(restored.appearance, book.appearance);
                        assert_eq!(restored.friends[0].peer, PeerId(3));
                    }
                }
            }
        }
        let mut raw = book.encode(false).unwrap();
        assert_eq!(&raw[..4], &[2, 7, 0, 150]);
        assert!(raw[4..] == original[1..]);
        for n in 0..raw.len() {
            assert!(Book::decode(&raw[..n]).is_err());
        }
        raw[2..4].copy_from_slice(&u16::MAX.to_be_bytes());
        let restored = Book::decode(&raw).unwrap();
        assert_eq!(restored.appearance.zoom, 100);
        assert!(restored.appearance.dark);
        raw[1] |= 8;
        assert!(matches!(Book::decode(&raw), Err(IncompleteHistory)));
        raw[0] = 255;
        assert!(matches!(Book::decode(&raw), Err(NewerHistory)));
    }

    #[test]
    fn recent_choices_need_a_newer_format_only_while_they_are_used() {
        let (root, account, dir, key, mut book) = profile_with_friend();
        book.friends.push(friend(9));
        let plain = book.encode(true).unwrap();
        assert!(plain[0] < 7);
        let orders = [Order::Newest, Order::Connected, Order::Name];
        let notes = ["", "Two words"];
        for bits in 0..192u8 {
            book.shares = Shares {
                picture: bits & 16 == 0,
                status: bits & 32 == 0,
                ..Shares::default()
            };
            book.alerts = Alerts {
                quiet: bits & 1 != 0,
                banners: bits & 2 != 0,
                sounds: bits & 4 != 0,
                previews: bits & 8 != 0,
            };
            book.appearance.order = orders[usize::from(bits >> 6)];
            for choices in 0..16u8 {
                let f = &mut book.friends[0];
                f.muted = choices & 1 != 0;
                f.favorite = choices & 2 != 0;
                f.online_alert = choices & 4 != 0;
                f.note = notes[usize::from(choices >> 3)].into();
                let bytes = book.encode(true).unwrap();
                let new = choices != 0
                    || book.appearance.order != Order::Newest
                    || book.shares != Shares::default()
                    || book.alerts != Alerts::default();
                assert_eq!(bytes[0] == 7, new);
                assert!(new || *bytes == *plain);
                let read = Book::decode(&bytes).unwrap();
                assert_eq!((read.alerts, read.shares), (book.alerts, book.shares));
                assert_eq!(read.appearance, book.appearance);
                let [kept, other] = &read.friends[..] else {
                    panic!("two contacts were saved");
                };
                let seen = (kept.muted, kept.favorite, kept.online_alert, &*kept.note);
                let f = &book.friends[0];
                assert_eq!(seen, (f.muted, f.favorite, f.online_alert, &*f.note));
                assert!(kept.verified && !other.recent());
                assert!(
                    (0..bytes.len())
                        .step_by(397)
                        .all(|n| Book::decode(&bytes[..n]).is_err())
                );
            }
        }
        // The last combination is one that doesn't exist.
        let mut bytes = book.encode(true).unwrap();
        assert_eq!(bytes[7], 191);
        bytes[7] = 255;
        assert!(matches!(Book::decode(&bytes), Err(IncompleteHistory)));
        let before = book.shares;
        for bits in 0..8u8 {
            book.shares.typing = bits & 1 == 0;
            book.shares.read = bits & 2 != 0;
            book.media.smileys = bits & 4 == 0;
            let mut bytes = book.encode(true).unwrap();
            assert_eq!((bytes[8], bytes[0]), (bits, 7));
            let read = Book::decode(&bytes).unwrap();
            assert_eq!((read.shares, read.media), (book.shares, book.media));
            for unknown in 3..8 {
                bytes[8] = bits | 1 << unknown;
                assert!(matches!(Book::decode(&bytes), Err(IncompleteHistory)));
            }
        }
        book.shares = before;
        book.media.smileys = true;
        // Notes are read only the way they are written.
        let long = "x".repeat(257);
        for text in ["two  spaces", " ", "line\nline", "nul\0", &long] {
            book.friends[0].note = text.into();
            let bytes = book.encode(true).unwrap();
            assert!(matches!(Book::decode(&bytes), Err(IncompleteHistory)));
        }
        // Someone who isn't a friend has a note, but none of the other choices.
        book.friends[0].note = "x".repeat(256);
        book.friends[1].bond = Some(Bond::Blocked);
        book.friends[1].note = "Spam".into();
        let read = Book::decode(&book.encode(true).unwrap()).unwrap();
        assert_eq!(read.friends[0].note.len(), 256);
        assert_eq!(read.friends[1].note, "Spam");
        for set in [
            |f: &mut Friend| f.muted = true,
            |f: &mut Friend| f.favorite = true,
            |f: &mut Friend| f.online_alert = true,
        ] {
            let mut wrong = friend(9);
            wrong.bond = Some(Bond::Blocked);
            set(&mut wrong);
            book.friends[1] = wrong;
            let bytes = book.encode(true).unwrap();
            assert!(matches!(Book::decode(&bytes), Err(IncompleteHistory)));
        }
        // The format before it refuses the choices.
        book.friends = vec![friend(8)];
        book.friends[0].bond = Some(Bond::Friend);
        (book.shares, book.alerts) = Default::default();
        book.appearance.order = Order::Newest;
        book.media.autoplay_gifs ^= true;
        let mut older = book.encode(true).unwrap();
        assert!(older[0] == 6 && Book::decode(&older).is_ok());
        book.friends[0].verified = true;
        let verified = book.encode(true).unwrap();
        let flags = (0..older.len())
            .find(|i| older[*i] != verified[*i])
            .unwrap();
        for bit in [32, 64, 128] {
            older[flags] ^= bit;
            assert!(matches!(Book::decode(&older), Err(IncompleteHistory)));
            older[flags] ^= bit;
        }
        book.friends.push(friend(9));

        let lock = lock(&dir).unwrap();
        let mut profile =
            Opened::start(account, dir.clone(), lock, key.clone(), book, true).unwrap();
        let (friend, pending) = (ChatId(0), ChatId(1));
        let mute = |profile: &mut Opened, on| profile.manage(friend, Management::Mute(on));
        mute(&mut profile, false).unwrap();
        let (kept, wanted) = (
            profile.alerts(),
            Alerts {
                quiet: true,
                ..Alerts::default()
            },
        );
        // A failed save changes nothing.
        let real = std::mem::replace(&mut profile.dir, root.join("absent"));
        assert!(profile.set_alerts(wanted).is_err() && profile.alerts() == kept);
        assert!(mute(&mut profile, true).is_err() && !profile.friend(friend).muted);
        profile.dir = real;
        profile.set_alerts(wanted).unwrap();
        mute(&mut profile, true).unwrap();
        assert!(profile.manage(pending, Management::Mute(true)).is_err());
        let saved = read_book(&dir, &account, &key).unwrap();
        assert!(saved.alerts == wanted && saved.friends[0].muted);
        let note = |profile: &mut Opened, text: &str| {
            profile.manage(friend, Management::Note(text.into()))
        };
        let real = std::mem::replace(&mut profile.dir, root.join("absent"));
        for change in [
            Management::Favorite(true),
            Management::OnlineAlert(true),
            Management::Note("Lost".into()),
        ] {
            assert!(profile.manage(friend, change).is_err());
        }
        let f = profile.friend(friend);
        assert!(!f.favorite && !f.online_alert && f.note.is_empty());
        profile.dir = real;
        profile.manage(friend, Management::Favorite(true)).unwrap();
        profile
            .manage(friend, Management::OnlineAlert(true))
            .unwrap();
        note(&mut profile, " Met in\n Porto ").unwrap();
        for text in ["nul\0".into(), "x".repeat(257)] {
            let refused = note(&mut profile, &text);
            assert!(refused == Err(ManageProblem::NoteNotValid));
        }
        let saved = read_book(&dir, &account, &key).unwrap();
        let f = &saved.friends[0];
        assert!(f.favorite && f.online_alert && f.muted && f.note == "Met in Porto");
        // Someone who is added again later starts without the choices. The note
        // belongs to the history and stays, also for someone who is blocked.
        for end in [Management::Remove, Management::Block] {
            profile.manage(friend, end).unwrap();
            let f = profile.friend(friend);
            assert!(!f.muted && !f.favorite && !f.online_alert && f.note == "Met in Porto");
            for change in [
                Management::Mute(true),
                Management::Favorite(true),
                Management::OnlineAlert(true),
            ] {
                assert!(profile.manage(friend, change).is_err());
            }
        }
        note(&mut profile, "").unwrap();
        let saved = read_book(&dir, &account, &key).unwrap();
        assert!(saved.friends[0].note.is_empty());
        drop(profile);
        fs::remove_dir_all(root).unwrap();
    }

    fn profile_with_friend() -> (PathBuf, Id, PathBuf, Secret, Book) {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(hex(&random::<16>().unwrap()));
        private_directory(&root, true).unwrap();
        let account: Id = hex(&random::<16>().unwrap()).as_bytes().try_into().unwrap();
        let dir = location(&root, &account);
        private_directory(&dir, true).unwrap();
        let signing = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
            .unwrap()
            .to_pkcs8v1()
            .unwrap();
        let mut contact = friend(8);
        contact.bond = Some(Bond::Friend);
        contact.verified = true;
        let key = Zeroizing::new(random().unwrap());
        let book = Book {
            appearance: Appearance::default(),
            status: String::new(),
            keys: Vec::new(),
            media: MediaSettings::default(),
            alerts: Alerts::default(),
            shares: Shares::default(),
            name: "Local".into(),
            signing: Zeroizing::new(signing.as_ref().to_vec()),
            history: Zeroizing::new(random().unwrap()),
            friends: vec![contact],
        };
        (root, account, dir, key, book)
    }

    #[test]
    fn retiring_a_contact_preserves_the_local_history_and_discards_connection_keys() {
        use crate::runtime::{Dial, Offer};
        use damson_core::{
            MessageKey,
            history::{History, Key},
        };

        let (root, account, dir, key, mut book) = profile_with_friend();
        let chat = ChatId(0);
        let peer = book.friends[0].peer;
        let old_route = book.friends[0].route.clone();
        let old_local = book.friends[0].local.clone();
        let old_remote = book.friends[0].remote.clone();
        let mut other = friend(9);
        other.bond = Some(Bond::Friend);
        book.friends.push(other);
        let start = |book, create| {
            Opened::start(
                account,
                dir.clone(),
                lock(&dir).unwrap(),
                key.clone(),
                book,
                create,
            )
            .unwrap()
        };
        let mut profile = start(book, true);
        let message = MessageKey {
            recipient: peer,
            message: 9,
        };
        assert!(profile.history.insert_outgoing(message, "earlier").unwrap());
        profile.history.save_draft(peer, "unfinished").unwrap();
        assert_eq!(
            profile.manage(chat, Management::Unblock),
            Err(ManageProblem::NotAllowed)
        );
        assert_eq!(
            profile.manage(ChatId(90), Management::Block),
            Err(ManageProblem::NotAllowed)
        );
        for label in ["x\ny".into(), "x".repeat(33)] {
            assert_eq!(
                profile.manage(chat, Management::Rename(label)),
                Err(ManageProblem::NameNotValid)
            );
        }
        profile
            .manage(chat, Management::Rename("  Custom  ".into()))
            .unwrap();
        let renamed = read_book(&dir, &account, &key).unwrap();
        assert_eq!(renamed.friends[0].display(), "Custom");
        assert_eq!(renamed.friends[0].name, "Peer");
        assert!(profile.friend(chat).verified);
        profile
            .manage(chat, Management::Rename(String::new()))
            .unwrap();
        assert_eq!(profile.friend(chat).display(), "Peer");
        assert_eq!(profile.book.encode(true).unwrap()[0], 1);

        profile
            .manage(chat, Management::Rename("Custom".into()))
            .unwrap();
        profile.dir = dir.join("absent");
        assert_eq!(
            profile.manage(chat, Management::Block),
            Err(ManageProblem::Storage(Problem::StorageUnavailable))
        );
        assert!(profile.friend(chat).verified && profile.friend(chat).can_connect());
        assert!(profile.friend(chat).route == old_route);
        profile.dir = dir.clone();
        profile.manage(chat, Management::Remove).unwrap();
        assert_eq!(profile.friend(chat).bond, Some(Bond::Removed));
        assert!(!profile.friend(chat).can_connect());
        profile.manage(chat, Management::Block).unwrap();
        assert!(profile.activate(chat, None).is_err());
        assert!(profile.verify(chat, &hex(&old_remote[..])).is_err());
        assert_eq!(
            profile.manage(chat, Management::Remove),
            Err(ManageProblem::NotAllowed)
        );
        profile.close().unwrap();
        drop(profile);

        let raw = vault::read(&dir.join("profile"), &key, &account, MAX_BOOK).unwrap();
        assert_eq!(raw[0], 3);
        for secret in [&old_route, &old_local, &old_remote] {
            assert!(!raw.windows(32).any(|s| s == &secret[..]));
        }
        for end in 0..raw.len() {
            assert!(Book::decode(&raw[..end]).is_err());
        }
        let mut reopened = start(Book::decode(&raw).unwrap(), false);
        let saved = reopened.friend(chat);
        assert!(saved.bond == Some(Bond::Blocked) && !saved.verified && !saved.can_connect());
        assert_eq!(saved.display(), "Custom");
        assert_eq!(saved.peer, peer);
        assert!(Offer::publish(&root, &reopened.identity, saved).is_err());
        assert!(matches!(
            Dial::reconnect(&root, &reopened.identity, saved),
            Ok(None)
        ));
        assert_eq!(reopened.friend(ChatId(1)).peer, PeerId(9));
        assert!(reopened.friend(ChatId(1)).can_connect());
        assert_eq!(
            reopened.history.draft(peer).unwrap().as_deref(),
            Some("unfinished")
        );
        let (_, row) = reopened
            .history
            .locate(Key::Outgoing(message))
            .unwrap()
            .unwrap();
        assert_eq!(row.text(), Some("earlier"));
        assert!(row.confirmation.is_none());
        reopened.manage(chat, Management::Unblock).unwrap();
        assert_eq!(reopened.friend(chat).bond, Some(Bond::Removed));
        assert!(!reopened.friend(chat).can_connect());
        assert!(reopened.activate(chat, None).is_err());
        assert_eq!(
            read_book(&dir, &account, &key).unwrap().friends[0].bond,
            Some(Bond::Removed)
        );
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn blocking_closes_the_offer_and_refuses_pending_and_future_requests() {
        use crate::link::{Answered, Ask, CodeProblem, RequestMatch, Tell, Ticket};
        use crate::runtime::{Dial, Offer, Output, Talk, Worker};
        let (root, account, dir, key, mut book) = profile_with_friend();
        let signing = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
            .unwrap()
            .to_pkcs8v1()
            .unwrap();
        let remote = Identity::from_pkcs8(signing.as_ref(), "Remote").unwrap();
        book.friends[0].public = remote.public_key().to_vec();
        let profile =
            Opened::start(account, dir.clone(), lock(&dir).unwrap(), key, book, true).unwrap();
        let chat = ChatId(0);
        let mut talk = Talk::new();
        talk.listener =
            Some(Offer::publish(&root, &profile.identity, profile.friend(chat)).unwrap());
        let mut offer = Offer::new(&profile.identity).unwrap();
        let code = offer.code().unwrap();
        let (events, rx) = std::sync::mpsc::sync_channel(64);
        let out = Output {
            audio: Default::default(),
            events,
            wake: Box::new(|| {}),
        };
        let mut worker = Worker {
            portraits: super::super::portraits::Portraits::none(),
            clips: Default::default(),
            access: Default::default(),
            media: None,
            incoming_id: 0,
            device_fault: false,
            draining: None,
            root: &root,
            profile,
            out: &out,
            talks: vec![talk],
            search: None,
            online: true,
            offer: Some(offer),
            joining: None,
            commits: Default::default(),
            routes: None,
            registry: None,
            request_id: 0,
            turn: 0,
        };
        let until = Instant::now() + Duration::from_secs(8);
        let step = |worker: &mut Worker<'_>| {
            assert!(Instant::now() < until);
            worker.poll();
            std::thread::sleep(Duration::from_millis(2));
        };
        let first = Dial::new(&code, &remote).unwrap();
        let pending = loop {
            step(&mut worker);
            if let Ok(Tell::Requests(list)) = rx.try_recv() {
                assert_eq!(list.len(), 1);
                assert_eq!(list[0].known, RequestMatch::SameKey(chat));
                break list[0].id;
            }
        };
        let manage = |change| Ask::Manage {
            chat,
            ticket: Ticket(1),
            change,
        };
        worker.command(manage(Management::Block));
        assert!(worker.talks[0].listener.is_none());
        assert!(worker.offer.as_ref().unwrap().requests().is_empty());
        assert!(matches!(rx.try_recv(), Ok(Tell::Requests(list)) if list.is_empty()));
        assert!(matches!(rx.try_recv(), Ok(Tell::Chats(list)) if list[0].bond == Bond::Blocked));
        assert!(matches!(
            rx.try_recv(),
            Ok(Tell::Managed { result: Ok(()), .. })
        ));
        worker.command(Ask::Answer {
            request: pending,
            accept: true,
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(Tell::Answered {
                how: Answered::Gone,
                ..
            })
        ));
        assert!(matches!(rx.try_recv(), Ok(Tell::Requests(list)) if list.is_empty()));
        // A request already acknowledged is disconnected. A new one
        // must never reach the acknowledged state.
        for (i, mut caller) in [first, Dial::new(&code, &remote).unwrap()]
            .into_iter()
            .enumerate()
        {
            loop {
                step(&mut worker);
                assert!(rx.try_recv().is_err());
                if let Some(result) = caller.poll() {
                    assert!(matches!(result, Err(CodeProblem::NotFound)));
                    break;
                }
                if i == 1 {
                    assert!(!caller.asked());
                }
            }
        }
        worker.command(Ask::Reconnect(chat));
        worker.command(Ask::Send {
            chat,
            ticket: Ticket(2),
            text: "hello".into(),
            answers: None,
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(Tell::Refused {
                why: Problem::NotConnected,
                ..
            })
        ));
        worker.command(manage(Management::Unblock));
        assert!(matches!(rx.try_recv(), Ok(Tell::Chats(list)) if list[0].bond == Bond::Removed));
        assert!(matches!(
            rx.try_recv(),
            Ok(Tell::Managed { result: Ok(()), .. })
        ));
        let _again = Dial::new(&code, &remote).unwrap();
        loop {
            step(&mut worker);
            assert!(worker.talks[0].listener.is_none() && worker.talks[0].dial.is_none());
            if let Ok(Tell::Requests(list)) = rx.try_recv() {
                assert_eq!(list.len(), 1);
                assert_eq!(list[0].known, RequestMatch::Returning);
                break;
            }
        }
        drop(worker);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn readding_a_friend_restores_history_but_blocking_stops_an_unread_send() {
        use crate::link::{Ask, CodeProblem, Tell, Ticket};
        use crate::runtime::{Output, Talk, Worker};
        use damson_core::{
            MessageKey,
            history::{History, Key},
        };
        use damson_transport::pairing::{Code, Invitation};
        use std::net::{Ipv4Addr, TcpListener};

        let (root, account, dir, key, mut book) = profile_with_friend();
        let signing = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
            .unwrap()
            .to_pkcs8v1()
            .unwrap();
        let remote = Identity::from_pkcs8(signing.as_ref(), "Remote").unwrap();
        book.friends[0].public = remote.public_key().to_vec();
        let profile = Opened::start(
            account,
            dir.clone(),
            lock(&dir).unwrap(),
            key.clone(),
            book,
            true,
        )
        .unwrap();
        let (events, rx) = std::sync::mpsc::sync_channel(64);
        let out = Output {
            audio: Default::default(),
            events,
            wake: Box::new(|| {}),
        };
        let mut worker = Worker {
            portraits: super::super::portraits::Portraits::none(),
            clips: Default::default(),
            access: Default::default(),
            media: None,
            incoming_id: 0,
            device_fault: false,
            draining: None,
            root: &root,
            profile,
            out: &out,
            talks: vec![Talk::new()],
            search: None,
            online: true,
            offer: None,
            joining: None,
            commits: Default::default(),
            routes: None,
            registry: None,
            request_id: 0,
            turn: 0,
        };
        let chat = ChatId(0);
        let message = MessageKey {
            recipient: worker.profile.friend(chat).peer,
            message: 9,
        };
        worker
            .profile
            .history
            .insert_outgoing(message, "earlier")
            .unwrap();
        let manage = |change| Ask::Manage {
            chat,
            ticket: Ticket(1),
            change,
        };
        worker.command(manage(Management::Rename("Saved".into())));
        worker.command(manage(Management::Remove));
        assert_eq!(worker.profile.friend(chat).bond, Some(Bond::Removed));
        let until = Instant::now() + Duration::from_secs(8);
        let pair = |local: &Identity| {
            let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let mut invitation = Invitation::create(&remote, &socket).unwrap();
            let code = Code::parse(&invitation.code().unwrap()).unwrap();
            let caller = local.clone();
            let job = std::thread::spawn(move || {
                let request = code.send_request(&caller, until).unwrap();
                request.decision(until).unwrap().unwrap()
            });
            let id = invitation
                .receive(socket.accept().unwrap().0, until)
                .unwrap();
            let remote = invitation.approve(id, until).unwrap();
            (job.join().unwrap(), remote)
        };
        let (contact, other) = pair(&worker.profile.identity);
        let job = std::thread::spawn(move || other.start_chat(PeerId(1), until).unwrap());
        assert_eq!(worker.connect(contact), Ok(chat));
        let mut remote_session = job.join().unwrap();
        assert_eq!(worker.profile.friend(chat).display(), "Saved");
        assert_eq!(worker.profile.friend(chat).peer, message.recipient);
        assert!(
            worker
                .profile
                .history
                .locate(Key::Outgoing(message))
                .unwrap()
                .is_some()
        );

        let cipher = EncryptedRecords::new(&random().unwrap()).unwrap();
        let mut history = Store::create(&root.join("other"), cipher).unwrap();
        let sent = remote_session
            .send("still in transit".into(), until, &mut history)
            .unwrap();
        // Another pairing could have been approved while the block was queued.
        let (late, _other) = pair(&worker.profile.identity);
        worker.command(manage(Management::Block));
        assert!(worker.talks[0].session.is_none());
        assert_eq!(worker.connect(late), Err(CodeProblem::Blocked));
        assert!(remote_session.next_event(until, &mut history).is_err());
        let (_, row) = history.locate(Key::Outgoing(sent)).unwrap().unwrap();
        assert!(row.confirmation.is_none());
        assert!(!rx.try_iter().any(|e| matches!(e, Tell::Row { .. })));
        let page = worker
            .profile
            .history
            .ordered_page(message.recipient, None)
            .unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(
            read_book(&dir, &account, &key).unwrap().friends[0].bond,
            Some(Bond::Blocked)
        );
        drop(history);
        drop(worker);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pairing_again_preserves_the_saved_name_and_history_owner_after_restart() {
        use damson_transport::pairing::{Code, Invitation};
        use std::net::{Ipv4Addr, TcpListener};
        use std::time::Duration;

        let (root, account, dir, key, mut book) = profile_with_friend();
        let signing = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
            .unwrap()
            .to_pkcs8v1()
            .unwrap();
        let remote = Identity::from_pkcs8(signing.as_ref(), "New label").unwrap();
        let old = &mut book.friends[0];
        old.public = remote.public_key().to_vec();
        old.name = "Saved name".into();
        let peer = old.peer;
        let start = |book, create| {
            Opened::start(
                account,
                dir.clone(),
                lock(&dir).unwrap(),
                key.clone(),
                book,
                create,
            )
            .unwrap()
        };
        let mut profile = start(book, true);
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut invitation = Invitation::create(&profile.identity, &socket).unwrap();
        let code = Code::parse(&invitation.code().unwrap()).unwrap();
        let until = Instant::now() + Duration::from_secs(8);
        let caller = std::thread::spawn(move || {
            let remote = code.send_request(&remote, until).unwrap();
            remote.decision(until).unwrap().unwrap()
        });
        let request = invitation
            .receive(socket.accept().unwrap().0, until)
            .unwrap();
        let contact = invitation.approve(request, until).unwrap();
        let _remote = caller.join().unwrap();
        assert_eq!(contact.name(), "New label");
        let (chat, replacement) = profile.stage(&contact).unwrap();
        assert_eq!(chat, ChatId(0));
        assert!(replacement.is_some());
        // Chosen while the other side still has to confirm.
        for change in [
            Management::Mute(true),
            Management::Favorite(true),
            Management::OnlineAlert(true),
            Management::Note("Old friend".into()),
        ] {
            profile.manage(chat, change).unwrap();
        }
        profile.activate(chat, replacement).unwrap();
        profile.close().unwrap();
        drop(profile);
        let again = start(read_book(&dir, &account, &key).unwrap(), false);
        assert_eq!(again.friends().len(), 1);
        let friend = again.friend(chat);
        assert_eq!(friend.peer, peer);
        assert_eq!(friend.name, "Saved name");
        assert!(friend.bond == Some(Bond::Friend) && !friend.verified && friend.muted);
        assert!(friend.favorite && friend.online_alert && friend.note == "Old friend");
        again.close().unwrap();
        drop(again);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invitation_progress_requires_a_reply_and_cancellation_is_scoped_to_one_attempt() {
        use crate::link::{Answered, Ask, CodeProblem, RequestMatch, Tell, Ticket};
        use crate::runtime::{Offer, Output, Worker};
        use std::time::Duration;
        let (root, account, dir, secret, mut book) = profile_with_friend();
        book.friends.clear();
        let profile = Opened::start(
            account,
            dir.clone(),
            lock(&dir).unwrap(),
            secret,
            book,
            true,
        )
        .unwrap();
        let (events, rx) = std::sync::mpsc::sync_channel(32);
        let out = Output {
            audio: Default::default(),
            events,
            wake: Box::new(|| {}),
        };
        let mut worker = Worker {
            portraits: super::super::portraits::Portraits::none(),
            clips: Default::default(),
            access: Default::default(),
            media: None,
            incoming_id: 0,
            device_fault: false,
            draining: None,
            profile,
            root: &root,
            out: &out,
            talks: Vec::new(),
            search: None,
            online: true,
            offer: None,
            joining: None,
            commits: Default::default(),
            routes: None,
            registry: None,
            request_id: 0,
            turn: 0,
        };
        let signing = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
            .unwrap()
            .to_pkcs8v1()
            .unwrap();
        let remote = Identity::from_pkcs8(signing.as_ref(), "Remote").unwrap();
        let mut offer = Some(Offer::new(&remote).unwrap());
        let code = offer.as_mut().unwrap().code().unwrap();
        let mut saved = friend(7);
        saved.bond = Some(Bond::Friend);
        saved.name = "lOCAL".into();
        let mut next = 0;
        let join = |ticket| Ask::Join {
            ticket,
            code: code.clone(),
        };
        let until = Instant::now() + Duration::from_secs(8);
        let step = |worker: &mut Worker<'_>| {
            assert!(Instant::now() < until);
            worker.poll();
            std::thread::sleep(Duration::from_millis(2));
        };
        worker.command(Ask::Join {
            ticket: Ticket(0),
            code: "not a code".into(),
        });
        assert!(
            rx.try_recv().unwrap()
                == Tell::Joined {
                    ticket: Ticket(0),
                    result: Err(CodeProblem::NotValid)
                }
        );
        for n in 1..=3 {
            let ticket = Ticket(n);
            if n == 3 {
                saved.public = worker.profile.identity.public_key().to_vec();
                saved.name = "Saved".into();
            }
            worker.command(join(ticket));
            // The listener has not accepted anything yet.
            step(&mut worker);
            assert!(rx.try_recv().is_err());
            worker.command(Ask::StopJoining {
                ticket: Ticket(n - 1),
            });
            if n == 1 {
                worker.command(Ask::StopJoining { ticket });
            } else {
                loop {
                    offer.as_mut().unwrap().poll(&mut next, &[]);
                    step(&mut worker);
                    if let Ok(tell) = rx.try_recv() {
                        assert!(tell == Tell::Asked { ticket });
                        break;
                    }
                }
                let original = offer.as_ref().unwrap().requests();
                assert_eq!(original.len(), 1);
                assert_eq!(original[0].known, RequestMatch::New);
                let friends = std::slice::from_ref(&saved);
                assert!(offer.as_mut().unwrap().refresh(&mut next, friends));
                assert!(!offer.as_mut().unwrap().refresh(&mut next, friends));
                assert!(matches!(
                    Offer::begin(&mut offer, original[0].id, true, friends, |_| false),
                    Err(Answered::Gone)
                ));
                let pending = offer.as_ref().unwrap().requests();
                assert_eq!(pending.len(), 1);
                let request = &pending[0];
                let expected = if n == 2 {
                    (RequestMatch::SameName, "Local")
                } else {
                    (RequestMatch::SameKey(ChatId(0)), "Saved")
                };
                assert_eq!((request.known, request.name.as_str()), expected);
                if n == 2 {
                    worker.command(Ask::StopJoining { ticket });
                } else {
                    assert!(matches!(
                        Offer::begin(&mut offer, request.id, false, friends, |_| false),
                        Err(Answered::Declined)
                    ));
                }
            }
            while worker.joining.is_some() {
                step(&mut worker);
            }
            let problem = if n == 3 {
                CodeProblem::Declined
            } else {
                CodeProblem::Stopped
            };
            assert!(
                rx.try_recv().unwrap()
                    == Tell::Joined {
                        ticket,
                        result: Err(problem)
                    }
            );
            worker.command(Ask::StopJoining { ticket });
            while !offer.as_ref().unwrap().requests().is_empty() {
                offer.as_mut().unwrap().poll(&mut next, &[]);
                step(&mut worker);
            }
            assert!(rx.try_recv().is_err());
            assert!(worker.profile.friends().is_empty());
        }
        worker.command(join(Ticket(4)));
        worker.command(Ask::GoOffline);
        assert!(
            rx.try_recv().unwrap()
                == Tell::Joined {
                    ticket: Ticket(4),
                    result: Err(CodeProblem::Stopped)
                }
        );
        assert!(worker.joining.is_none());
        drop(worker);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn asking_again_replaces_only_the_same_persons_request() {
        use crate::link::{Answered, Request, RequestMatch};
        use crate::runtime::Offer;
        use damson_transport::pairing::{Code, Waiting};
        use std::time::Duration;
        let identity = |name| {
            let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).unwrap();
            Identity::from_pkcs8(key.to_pkcs8v1().unwrap().as_ref(), name).unwrap()
        };
        let [host, friend, namesake] = ["Host", "Remote", "Remote"].map(identity);
        let mut offer = Offer::new(&host).unwrap();
        let code = offer.code().unwrap();
        let until = Instant::now() + Duration::from_secs(8);
        let mut next = 0;
        // Record each request list published while the local request is pending.
        let mut ask = |offer: &mut Offer, profile: &Identity| -> (Waiting, Vec<Vec<Request>>) {
            let code = Code::parse(&code).unwrap();
            let mut opening = code.begin_request(profile, until).unwrap();
            let mut shown = Vec::new();
            let mut waiting = None;
            let previous = next;
            loop {
                assert!(Instant::now() < until);
                if offer.poll(&mut next, &[]) {
                    shown.push(offer.requests());
                }
                // The requester can read READY before the listener polls its writer.
                if waiting.is_none() {
                    waiting = opening.poll().transpose().unwrap();
                }
                if next != previous
                    && let Some(request) = waiting.take()
                {
                    return (request, shown);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let ids = |list: &[Request]| list.iter().map(|r| r.id).collect::<Vec<_>>();

        let (mut stale, _) = ask(&mut offer, &friend);
        let first = offer.requests()[0].id;
        let (mut other, _) = ask(&mut offer, &namesake);
        let both = offer.requests();
        assert_eq!(both.len(), 2);
        assert_eq!(both[0].name, both[1].name);
        let second = both[1].id;

        // Submit a replacement request while the original is pending at both endpoints.
        assert!(!stale.ready());
        let (mut live, shown) = ask(&mut offer, &friend);
        let now = offer.requests();
        assert_eq!(now.len(), 2);
        assert_eq!(now[0].id, second);
        let third = now[1].id;
        assert!(third != first && third != second);
        assert!(now.iter().all(|r| r.known == RequestMatch::New));
        // Publish the replacement without briefly displaying duplicate requests.
        assert_eq!(
            shown.iter().map(|l| ids(l)).collect::<Vec<_>>(),
            [ids(&now)]
        );

        // A stale response must not apply to either active request.
        let mut offer = Some(offer);
        for accept in [true, false] {
            assert!(matches!(
                Offer::begin(&mut offer, first, accept, &[], |_| false),
                Err(Answered::Gone)
            ));
        }
        assert_eq!(ids(&offer.as_ref().unwrap().requests()), [second, third]);
        while !stale.ready() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!other.ready() && !live.ready());

        let key = friend.public_key().to_vec();
        let mut reply = Offer::begin(&mut offer, third, true, &[], |_| false)
            .ok()
            .unwrap();
        let accepted = live.decision(until).unwrap().unwrap();
        while !reply.result.finished() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(2));
        }
        let contact = reply.result.poll().unwrap().unwrap().ok().unwrap();
        assert!(contact.public_key() == key);
        assert!(accepted.public_key() == host.public_key());
        assert!(other.decision(until).is_err());
    }

    #[test]
    fn closing_during_a_send_preserves_only_the_unsent_draft_on_reopen() {
        use crate::link::{Ask, Problem, Sending, Tell, Ticket};
        use crate::runtime::{Check, Output, Talk, Worker};
        use damson_core::{
            MessageKey,
            history::{History, Key},
        };
        let chat = ChatId(0);
        let sent = Ticket(1);
        let key = MessageKey {
            recipient: PeerId(8),
            message: 9,
        };
        let keep = |n, suffix: &str| Ask::KeepDraft {
            chat,
            ticket: Ticket(n),
            text: format!("hello{suffix}"),
            sending: Some(Sending {
                ticket: sent,
                rest: suffix.into(),
            }),
        };
        // A committed send, a failed insert and an ambiguous result can
        // all reach shutdown before the window hears the answer.
        for saved_text in [Some("hello"), None, Some("different")] {
            for settle_early in [false, true] {
                let (root, account, dir, secret, book) = profile_with_friend();
                let start = |book, create| {
                    Opened::start(
                        account,
                        dir.clone(),
                        lock(&dir).unwrap(),
                        secret.clone(),
                        book,
                        create,
                    )
                    .unwrap()
                };
                let (events, rx) = std::sync::mpsc::sync_channel(32);
                let out = Output {
                    audio: Default::default(),
                    events,
                    wake: Box::new(|| {}),
                };
                let mut worker = Worker {
                    portraits: super::super::portraits::Portraits::none(),
                    clips: Default::default(),
                    access: Default::default(),
                    media: None,
                    incoming_id: 0,
                    device_fault: false,
                    draining: None,
                    profile: start(book, true),
                    root: &root,
                    out: &out,
                    talks: vec![Talk::new()],
                    search: None,
                    online: false,
                    offer: None,
                    joining: None,
                    commits: Default::default(),
                    routes: None,
                    registry: None,
                    request_id: 0,
                    turn: 0,
                };
                worker
                    .profile
                    .history
                    .save_draft(key.recipient, "hello")
                    .unwrap();
                if let Some(text) = saved_text {
                    assert!(worker.profile.history.insert_outgoing(key, text).unwrap());
                }
                worker.talks[0].checking = Some(Check::new(
                    Key::Outgoing(key),
                    sent,
                    "hello".into(),
                    Problem::StorageBusy,
                ));
                if settle_early {
                    worker.recheck(chat);
                }
                worker.command(keep(2, " earlier"));
                worker.command(keep(3, " later"));
                worker.finish_drafts();
                let events: Vec<_> = rx.try_iter().collect();
                assert!(events.contains(&Tell::DraftKept {
                    chat,
                    ticket: Ticket(3),
                    result: Ok(())
                }));
                assert_eq!(
                    events.contains(&Tell::Saved { chat, ticket: sent }),
                    saved_text == Some("hello")
                );
                worker.profile.close().unwrap();
                let Worker { profile, .. } = worker;
                drop(profile);
                let again = start(read_book(&dir, &account, &secret).unwrap(), false);
                let mut worker = Worker {
                    portraits: super::super::portraits::Portraits::none(),
                    profile: again,
                    ..worker
                };
                worker.load_draft(chat);
                let expected = if saved_text == Some("hello") {
                    " later"
                } else {
                    "hello later"
                };
                assert!(
                    rx.try_recv().unwrap()
                        == Tell::Draft {
                            chat,
                            text: expected.into()
                        }
                );
                // A rejected send must never use the previous send's
                // successful outcome when saving its draft.
                worker.command(Ask::Send {
                    chat,
                    ticket: sent,
                    text: " ".into(),
                    answers: None,
                });
                worker.command(keep(4, " again"));
                assert!(matches!(
                    rx.try_recv(),
                    Ok(Tell::Refused {
                        why: Problem::Empty,
                        ..
                    })
                ));
                assert!(matches!(
                    rx.try_recv(),
                    Ok(Tell::DraftKept { result: Ok(()), .. })
                ));
                assert_eq!(
                    worker
                        .profile
                        .history
                        .draft(key.recipient)
                        .unwrap()
                        .as_deref(),
                    Some("hello again")
                );
                drop(worker);
                fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn appearance_changes_survive_reopening_and_failed_saves_keep_the_last_choice() {
        use crate::link::{Ask, Tell, Ticket};
        use crate::runtime::{Output, Talk, Worker};
        let (root, account, dir, key, book) = profile_with_friend();
        let start = |book, create| {
            Opened::start(
                account,
                dir.clone(),
                lock(&dir).unwrap(),
                key.clone(),
                book,
                create,
            )
            .unwrap()
        };
        let (events, rx) = std::sync::mpsc::sync_channel(8);
        let output = Output {
            audio: Default::default(),
            events,
            wake: Box::new(|| {}),
        };
        let mut worker = Worker {
            portraits: super::super::portraits::Portraits::none(),
            clips: Default::default(),
            access: Default::default(),
            media: None,
            incoming_id: 0,
            device_fault: false,
            draining: None,
            search: None,
            profile: start(book, true),
            root: &root,
            out: &output,
            talks: vec![Talk::new()],
            online: false,
            offer: None,
            joining: None,
            commits: Default::default(),
            routes: None,
            registry: None,
            request_id: 0,
            turn: 0,
        };
        let value = Appearance {
            dark: true,
            zoom: 125,
            layout: Layout::Shelf,
            compact: false,
            order: Order::Name,
        };
        worker.command(Ask::SetAppearance {
            ticket: Ticket(1),
            value,
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(Tell::AppearanceSaved {
                ticket: Ticket(1),
                result: Ok(())
            })
        ));
        let running = read_book(&dir, &account, &key).unwrap();
        assert_eq!(running.appearance, value);
        assert!(!running.friends[0].verified);
        assert!(worker.profile.friend(ChatId(0)).verified);

        worker.profile.dir = dir.join("absent");
        worker.command(Ask::SetAppearance {
            ticket: Ticket(2),
            value: Appearance::default(),
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(Tell::AppearanceSaved {
                ticket: Ticket(2),
                result: Err(StorageUnavailable)
            })
        ));
        assert_eq!(worker.profile.appearance(), value);
        assert!(rx.try_recv().is_err());
        worker.profile.dir = dir.clone();
        worker.profile.close().unwrap();
        drop(worker);

        let saved = read_book(&dir, &account, &key).unwrap();
        assert!(saved.friends[0].verified);
        let mut again = start(saved, false);
        assert_eq!(again.appearance(), value);
        again
            .set_appearance(Appearance { zoom: 101, ..value })
            .unwrap();
        assert_eq!(again.appearance().zoom, 100);
        again.set_appearance(Appearance::default()).unwrap();
        again.close().unwrap();
        let original = vault::read(&dir.join("profile"), &key, &account, MAX_BOOK).unwrap();
        assert_eq!(original[0], 1);
        let reset = Book::decode(&original).unwrap();
        assert_eq!(reset.appearance, Appearance::default());
        assert!(reset.friends[0].verified);
        drop(again);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_pending_contact_stays_pending_and_cannot_be_verified() {
        let mut book = Book {
            appearance: Appearance::default(),
            status: String::new(),
            keys: Vec::new(),
            media: MediaSettings::default(),
            alerts: Alerts::default(),
            shares: Shares::default(),
            name: String::from("Local"),
            signing: Zeroizing::new(random::<32>().unwrap().to_vec()),
            history: Zeroizing::new(random().unwrap()),
            friends: vec![friend(1)],
        };
        let mut raw = book.encode(true).unwrap();
        let restored = Book::decode(&raw).unwrap();
        assert!(
            restored.friends.len() == 1
                && restored.friends[0].bond.is_none()
                && !restored.friends[0].verified
        );
        assert!(restored.friends[0].route == book.friends[0].route);
        for n in 0..raw.len() {
            assert!(Book::decode(&raw[..n]).is_err());
        }
        raw.push(0);
        assert!(Book::decode(&raw).is_err());
        book.friends[0].verified = true;
        assert!(Book::decode(&book.encode(true).unwrap()).is_err());
        book.friends[0].bond = Some(Bond::Friend);
        let restored = Book::decode(&book.encode(true).unwrap()).unwrap();
        let running = Book::decode(&book.encode(false).unwrap()).unwrap();
        assert!(running.friends[0].bond == Some(Bond::Friend) && !running.friends[0].verified);
        assert!(restored.friends[0].verified);
        book.friends.push(friend(1));
        assert!(Book::decode(&book.encode(true).unwrap()).is_err());
        book.friends[1].peer = PeerId(2);
        book.friends[1].public = book.friends[0].public.clone();
        assert!(Book::decode(&book.encode(true).unwrap()).is_err());
    }
}
