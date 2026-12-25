//! A profile is a locked directory, an encrypted contact book and a separate history.
use super::{
    keychain,
    vault::{self, Result, Secret, disk, hex, private_directory, random},
};
use crate::link::{
    Appearance, ChatId, Layout, Profile, ProfileId,
    ProfileProblem::{self, *},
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
const MAX_FRIENDS: usize = 64;
const MAX_BOOK: usize = 2 * 1024 * 1024;
const MAX_DER: usize = 16 * 1024;
type Id = [u8; 32];
pub(super) type Store = SqliteHistory<EncryptedRecords>;

pub(super) struct Friend {
    pub peer: PeerId,
    pub name: String,
    pub public: Vec<u8>,
    pub local: Secret,
    pub remote: Secret,
    pub route: Secret,
    pub verified: bool,
    pub active: bool,
}

struct Book {
    appearance: Appearance,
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
            MAX_DER + 256 + self.friends.len() * (MAX_DER + 300),
        ));
        // Keep the original format readable by older clients until a profile
        // needs to store non-default preferences.
        if self.appearance == Appearance::default() {
            buf.push(1);
        } else {
            let a = self.appearance;
            let flags = u8::from(a.dark)
                | (u8::from(a.compact) << 1)
                | (u8::from(a.layout == Layout::Shelf) << 2);
            buf.extend_from_slice(&[2, flags]);
            buf.extend_from_slice(&a.zoom.to_be_bytes());
        }
        field(&mut buf, self.name.as_bytes())?;
        field(&mut buf, &self.signing)?;
        buf.extend_from_slice(&self.history[..]);
        buf.extend_from_slice(&(self.friends.len() as u16).to_be_bytes());
        for f in &self.friends {
            buf.extend_from_slice(&f.peer.0.to_be_bytes());
            field(&mut buf, f.name.as_bytes())?;
            field(&mut buf, &f.public)?;
            for secret in [&f.local, &f.remote, &f.route] {
                buf.extend_from_slice(&secret[..]);
            }
            buf.push(u8::from(preserve_verification && f.verified) | (u8::from(f.active) << 1));
        }
        Ok(buf)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader(bytes);
        let appearance = match r.array()? {
            [1] => Appearance::default(),
            [2] => {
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
                }
                .normalized()
            }
            _ => return Err(NewerHistory),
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
            let local = Zeroizing::new(r.array()?);
            let remote = Zeroizing::new(r.array()?);
            let route = Zeroizing::new(r.array()?);
            let [flags] = r.array()?;
            if !matches!(flags, 0 | 2 | 3)
                || friends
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
                active: flags & 2 != 0,
            });
        }
        if !r.0.is_empty() {
            return Err(IncompleteHistory);
        }
        Ok(Self {
            appearance,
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
fn lock(dir: &Path) -> Result<File> {
    private_directory(dir, false)?;
    super::win32::lock(dir)
}

#[cfg(not(windows))]
fn lock(dir: &Path) -> Result<File> {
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
        if !valid_name(name) {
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

    pub fn set_appearance(&mut self, value: Appearance) -> Result<()> {
        let previous = self.book.appearance;
        self.book.appearance = value.normalized();
        // A failed sync can follow replacement. Always perform a requested
        // save, even when the value matches our last confirmed settings.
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
    pub fn friends(&self) -> &[Friend] {
        &self.book.friends
    }
    pub fn friend(&self, id: ChatId) -> &Friend {
        &self.book.friends[id.0 as usize]
    }
    pub fn stage(&mut self, contact: &Contact) -> Result<(ChatId, Option<Friend>)> {
        let public = contact.public_key();
        if self.identity.public_key() == public || !valid_name(contact.name()) {
            return Err(IncompleteHistory);
        }
        let existing = self.friends().iter().position(|f| f.public == public);
        let index = existing.unwrap_or(self.friends().len());
        if index >= MAX_FRIENDS {
            return Err(StorageUnavailable);
        }
        let (local, remote, route) = contact.contact_secrets();
        let friend = Friend {
            peer: existing
                .map(|i| self.friends()[i].peer)
                .unwrap_or_else(|| contact.peer()),
            name: existing
                .filter(|i| self.friends()[*i].active)
                .map(|i| self.friends()[i].name.clone())
                .unwrap_or_else(|| contact.name().to_owned()),
            public: public.to_vec(),
            local: Zeroizing::new(*local),
            remote: Zeroizing::new(*remote),
            route: Zeroizing::new(*route),
            verified: false,
            active: false,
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
        if existing.is_some_and(|i| self.friends()[i].active) {
            self.book.friends[index].verified = false;
            self.save()?;
            return Ok((ChatId(index as u64), Some(friend)));
        }
        let previous = if let Some(i) = existing {
            Some(std::mem::replace(&mut self.book.friends[i], friend))
        } else {
            self.book.friends.push(friend);
            None
        };
        if let Err(e) = self.save() {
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
        if let Some(mut friend) = replacement {
            let original = self.friend(id);
            if friend.public != original.public || friend.peer != original.peer {
                return Err(IncompleteHistory);
            }
            friend.active = true;
            let old = std::mem::replace(&mut self.book.friends[id.0 as usize], friend);
            if let Err(e) = self.save() {
                self.book.friends[id.0 as usize] = old;
                return Err(e);
            }
            return Ok(());
        }
        if self.friend(id).active {
            return Ok(());
        }
        self.book.friends[id.0 as usize].active = true;
        if let Err(e) = self.save() {
            self.book.friends[id.0 as usize].active = false;
            return Err(e);
        }
        Ok(())
    }
    pub fn verify(&mut self, id: ChatId, value: &str) -> Result<bool> {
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
    use super::*;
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
            active: false,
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
        f.active = true;
        f.verified = true;
        let correct = hex(&f.remote[..]);
        let key = Zeroizing::new(random().unwrap());
        let book = Book {
            appearance: Appearance::default(),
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
            events,
            wake: Box::new(|| {}),
        };
        let mut worker = Worker {
            search: None,
            profile: opened,
            root: &root,
            out: &out,
            talks: vec![Talk::new()],
            online: true,
            offer: None,
            joining: None,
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
        contact.active = true;
        contact.verified = true;
        let key = Zeroizing::new(random().unwrap());
        let book = Book {
            appearance: Appearance::default(),
            name: "Local".into(),
            signing: Zeroizing::new(signing.as_ref().to_vec()),
            history: Zeroizing::new(random().unwrap()),
            friends: vec![contact],
        };
        (root, account, dir, key, book)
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
        profile.activate(chat, replacement).unwrap();
        profile.close().unwrap();
        drop(profile);
        let again = start(read_book(&dir, &account, &key).unwrap(), false);
        assert_eq!(again.friends().len(), 1);
        let friend = again.friend(chat);
        assert_eq!(friend.peer, peer);
        assert_eq!(friend.name, "Saved name");
        assert!(friend.active && !friend.verified);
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
            events,
            wake: Box::new(|| {}),
        };
        let mut worker = Worker {
            profile,
            root: &root,
            out: &out,
            talks: Vec::new(),
            search: None,
            online: true,
            offer: None,
            joining: None,
            request_id: 0,
            turn: 0,
        };
        let signing = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
            .unwrap()
            .to_pkcs8v1()
            .unwrap();
        let remote = Identity::from_pkcs8(signing.as_ref(), "Remote").unwrap();
        let mut offer = Offer::new(&remote).unwrap();
        let code = offer.code().unwrap();
        let mut saved = friend(7);
        saved.active = true;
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
                    offer.poll(&mut next, &[]);
                    step(&mut worker);
                    if let Ok(tell) = rx.try_recv() {
                        assert!(tell == Tell::Asked { ticket });
                        break;
                    }
                }
                let original = offer.requests();
                assert_eq!(original.len(), 1);
                assert_eq!(original[0].known, RequestMatch::New);
                let friends = std::slice::from_ref(&saved);
                assert!(offer.refresh(&mut next, friends));
                assert!(!offer.refresh(&mut next, friends));
                assert!(matches!(
                    offer.answer(original[0].id, true),
                    Err(Answered::Gone)
                ));
                let pending = offer.requests();
                assert_eq!(pending.len(), 1);
                let request = &pending[0];
                let expected = if n == 2 {
                    (RequestMatch::SameName, "Local")
                } else {
                    (RequestMatch::SameKey, "Saved")
                };
                assert_eq!((request.known, request.name.as_str()), expected);
                if n == 2 {
                    worker.command(Ask::StopJoining { ticket });
                } else {
                    assert!(matches!(
                        offer.answer(request.id, false),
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
            while !offer.requests().is_empty() {
                offer.poll(&mut next, &[]);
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
                    events,
                    wake: Box::new(|| {}),
                };
                let mut worker = Worker {
                    profile: start(book, true),
                    root: &root,
                    out: &out,
                    talks: vec![Talk::new()],
                    search: None,
                    online: false,
                    offer: None,
                    joining: None,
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
                // A disconnected send is refused immediately. Its draft
                // must never use the previous send's successful outcome.
                worker.command(Ask::Send {
                    chat,
                    ticket: sent,
                    text: "hello".into(),
                });
                worker.command(keep(4, " again"));
                assert!(matches!(
                    rx.try_recv(),
                    Ok(Tell::Refused {
                        why: Problem::NotConnected,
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
            events,
            wake: Box::new(|| {}),
        };
        let mut worker = Worker {
            search: None,
            profile: start(book, true),
            root: &root,
            out: &output,
            talks: vec![Talk::new()],
            online: false,
            offer: None,
            joining: None,
            request_id: 0,
            turn: 0,
        };
        let value = Appearance {
            dark: true,
            zoom: 125,
            layout: Layout::Shelf,
            compact: false,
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
            name: String::from("Local"),
            signing: Zeroizing::new(random::<32>().unwrap().to_vec()),
            history: Zeroizing::new(random().unwrap()),
            friends: vec![friend(1)],
        };
        let mut raw = book.encode(true).unwrap();
        let restored = Book::decode(&raw).unwrap();
        assert!(
            restored.friends.len() == 1
                && !restored.friends[0].active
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
        book.friends[0].active = true;
        let restored = Book::decode(&book.encode(true).unwrap()).unwrap();
        let running = Book::decode(&book.encode(false).unwrap()).unwrap();
        assert!(running.friends[0].active && !running.friends[0].verified);
        assert!(restored.friends[0].verified);
        book.friends.push(friend(1));
        assert!(Book::decode(&book.encode(true).unwrap()).is_err());
        book.friends[1].peer = PeerId(2);
        book.friends[1].public = book.friends[0].public.clone();
        assert!(Book::decode(&book.encode(true).unwrap()).is_err());
    }
}
