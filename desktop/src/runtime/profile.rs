//! A profile is a locked directory, an encrypted contact book and a separate history.
use super::{
    keychain,
    vault::{self, Result, Secret, disk, hex, private_directory, random},
};
use crate::link::{
    ChatId, Profile, ProfileId,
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
    fn encode(&self) -> Result<Zeroizing<Vec<u8>>> {
        let mut buf = Zeroizing::new(Vec::with_capacity(
            MAX_DER + 256 + self.friends.len() * (MAX_DER + 300),
        ));
        buf.push(1);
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
            buf.push(u8::from(f.verified) | (u8::from(f.active) << 1));
        }
        Ok(buf)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader(bytes);
        if r.array::<1>()? != [1] {
            return Err(NewerHistory);
        }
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

fn lock(dir: &Path) -> Result<File> {
    private_directory(dir, false)?;
    let file = File::open(dir).map_err(disk)?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => InUse,
        std::fs::TryLockError::Error(e) => disk(e),
    })?;
    Ok(file)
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
                    .and_then(|_| keychain::load(id))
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
        let key = keychain::load(&account)?;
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
            name: name.to_owned(),
            signing: Zeroizing::new(signing.as_ref().to_vec()),
            history: Zeroizing::new(random()?),
            friends: Vec::new(),
        };
        let dir = location(&self.root, &account);
        private_directory(&dir, true)?;
        let guard = lock(&dir)?;
        // Refusing a Keychain operation must not leave a phantom profile or database.
        if let Err(e) = keychain::store(&account, &key) {
            let _ = fs::remove_dir(&dir);
            return Err(e);
        }
        let opened = match Opened::start(account, dir, guard, key, book, true) {
            Ok(opened) => opened,
            Err(e) => {
                keychain::remove(&account)?;
                return Err(e);
            }
        };
        if let Err(e) = opened.save() {
            // A directory sync can fail after publication. Keep the key
            // unless absence of the encrypted file is certain.
            if matches!(opened.dir.join("profile").try_exists(), Ok(false)) {
                keychain::remove(&account)?;
            }
            return Err(e);
        }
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
            Store::open(&path, cipher)
        }
        .map_err(profile_error)?;
        Ok(Self {
            account,
            dir,
            key,
            book,
            identity,
            history,
            _guard: guard,
        })
    }
    fn save(&self) -> Result<()> {
        vault::write(
            &self.dir.join("profile"),
            &self.key,
            &self.account,
            self.book.encode()?,
        )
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
    pub fn stage(&mut self, contact: &Contact) -> Result<ChatId> {
        let public = contact.public_key();
        if self.identity.public_key() == public || !valid_name(contact.name()) {
            return Err(IncompleteHistory);
        }
        let existing = self.friends().iter().position(|f| f.public == public);
        let index = existing.unwrap_or(self.friends().len());
        if index >= MAX_FRIENDS || existing.is_some_and(|i| self.friends()[i].active) {
            return Err(StorageUnavailable);
        }
        let (local, remote, route) = contact.contact_secrets();
        let friend = Friend {
            peer: contact.peer(),
            name: contact.name().to_owned(),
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
        Ok(ChatId(index as u64))
    }
    pub fn activate(&mut self, id: ChatId) -> Result<()> {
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
        let f = &mut self.book.friends[id.0 as usize];
        let expected = Zeroizing::new(hex(&f.remote[..]));
        let matches = aws_lc_rs::constant_time::verify_slices_are_equal(
            value.as_bytes(),
            expected.as_bytes(),
        )
        .is_ok();
        f.verified = matches;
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
    fn a_pending_contact_stays_pending_and_cannot_be_verified() {
        let mut book = Book {
            name: String::from("Local"),
            signing: Zeroizing::new(random::<32>().unwrap().to_vec()),
            history: Zeroizing::new(random().unwrap()),
            friends: vec![friend(1)],
        };
        let mut raw = book.encode().unwrap();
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
        assert!(Book::decode(&book.encode().unwrap()).is_err());
        book.friends[0].active = true;
        let restored = Book::decode(&book.encode().unwrap()).unwrap();
        assert!(restored.friends[0].verified);
        book.friends.push(friend(1));
        assert!(Book::decode(&book.encode().unwrap()).is_err());
        book.friends[1].peer = PeerId(2);
        book.friends[1].public = book.friends[0].public.clone();
        assert!(Book::decode(&book.encode().unwrap()).is_err());
    }
}
