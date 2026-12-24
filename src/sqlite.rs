//! SQLite history for one private profile directory.
//!
//! The caller supplies record protection. SQL sees opaque tags, sealed records,
//! sizes and local order. Callers must never accept arbitrary database paths.

use crate::history::{Entry, History, Key, PAGE_SIZE, Page, Unreadable};
use crate::{IncomingKey, MessageKey, PeerId, validate};
use rusqlite::config::DbConfig;
use rusqlite::limits::Limit;
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub type Tag = [u8; 32];

#[derive(Debug, PartialEq, Eq)]
pub enum ProtectionError {
    Unavailable,
    InvalidRecord,
}

/// Tags must be stable, opaque, scoped to this profile and distinct for each
/// purpose. The key tag must include the peer, direction and message ID.
/// Seal the full entry, binding it to this profile and position. Verify that
/// binding on open. Use the provider's fresh nonce for every seal, including
/// retries and confirmations. Positions can be reused. Distinguish key
/// unavailability from a record that failed authentication.
pub trait RecordProtection {
    fn profile_tag(&self) -> Result<Tag, ProtectionError>;
    fn peer_tag(&self, peer: PeerId) -> Result<Tag, ProtectionError>;
    fn key_tag(&self, key: Key) -> Result<Tag, ProtectionError>;
    fn seal(&self, position: i64, entry: &Entry) -> Result<Vec<u8>, ProtectionError>;
    fn open(&self, position: i64, sealed: &[u8]) -> Result<Entry, ProtectionError>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Directory(std::io::ErrorKind),
    Database(Option<rusqlite::ErrorCode>),
    InvalidStore,
    IncompleteStore,
    NewerSchema,
    WrongProfile,
    InvalidEntry,
    InvalidCursor,
    MissingOutgoing,
    MismatchedReceipt,
    Unavailable,
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        // Keep paths and underlying SQL diagnostics out of errors sent to the UI.
        Self::Database(error.sqlite_error_code())
    }
}

impl From<ProtectionError> for Error {
    fn from(error: ProtectionError) -> Self {
        match error {
            ProtectionError::Unavailable => Self::Unavailable,
            ProtectionError::InvalidRecord => Self::InvalidEntry,
        }
    }
}

pub struct SqliteHistory<P> {
    db: Connection,
    protection: P,
}

/// Opaque continuation from an earlier page in the same profile and conversation.
pub struct Cursor {
    profile: Tag,
    peer: PeerId,
    before: i64,
}

// The persisted format has its own bounds so changing input policy cannot
// silently make previously saved messages unreadable.
const MAX_STORED_TEXT: usize = 64 * 1024;
const MAX_RECORD_BYTES: usize = MAX_STORED_TEXT + 4096;
const SCHEMA_VERSION: i64 = 1;

fn store_path(directory: &Path) -> Result<PathBuf, Error> {
    if !directory.is_absolute() {
        return Err(Error::InvalidStore);
    }
    let leaf = directory.file_name().ok_or(Error::InvalidStore)?;
    // The caller owns the parent. Resolve aliases there, never at the store itself.
    let parent = directory
        .parent()
        .ok_or(Error::InvalidStore)?
        .canonicalize()
        .map_err(|e| Error::Directory(e.kind()))?;
    let path = parent.join(leaf);
    if path.is_symlink() {
        return Err(Error::InvalidStore);
    }
    Ok(path)
}

impl<P: RecordProtection> SqliteHistory<P> {
    /// Create a new storage directory under a trusted, private profile root.
    /// Existing directories, including partially initialized ones, are preserved.
    pub fn create(directory: &Path, protection: P) -> Result<Self, Error> {
        let directory = store_path(directory)?;
        let profile = protection.profile_tag()?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&directory)
            .map_err(|e| Error::Directory(e.kind()))?;
        Self::connect(&directory, protection, profile, true)
    }

    /// Reopen only an initialized store. Never replace a missing database.
    pub fn open(directory: &Path, protection: P) -> Result<Self, Error> {
        let profile = protection.profile_tag()?;
        let directory = store_path(directory)?;
        if directory.is_dir()
            && !directory
                .join("history.sqlite")
                .try_exists()
                .map_err(|e| Error::Directory(e.kind()))?
        {
            return Err(Error::IncompleteStore);
        }
        Self::connect(&directory, protection, profile, false)
    }

    fn connect(directory: &Path, protection: P, profile: Tag, create: bool) -> Result<Self, Error> {
        let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        if create {
            flags |= OpenFlags::SQLITE_OPEN_CREATE;
        }
        let mut db = Connection::open_with_flags(directory.join("history.sqlite"), flags)?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.set_limit(Limit::SQLITE_LIMIT_LENGTH, 128 * 1024)?;
        db.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
        for (setting, wanted) in [
            (DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true),
            (DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false),
            (DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false),
            (DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false),
        ] {
            if db.set_db_config(setting, wanted)? != wanted {
                return Err(Error::InvalidStore);
            }
        }
        if !create {
            match db.query_one("PRAGMA user_version", [], |row| row.get::<_, i64>(0))? {
                SCHEMA_VERSION => (),
                0 => return Err(Error::IncompleteStore),
                version if version > SCHEMA_VERSION => return Err(Error::NewerSchema),
                _ => return Err(Error::InvalidStore),
            }
        } else {
            db.execute_batch("PRAGMA page_size=8192;")?;
            let mode: String = db.query_one("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
            if mode != "wal" {
                return Err(Error::InvalidStore);
            }
        }
        db.execute_batch(
            "PRAGMA synchronous=FULL;
             PRAGMA fullfsync=ON;
             PRAGMA checkpoint_fullfsync=ON;
             PRAGMA cache_size=-2048;",
        )?;
        let mode: String = db.query_one("PRAGMA journal_mode", [], |row| row.get(0))?;
        if mode != "wal" || db.is_readonly(rusqlite::MAIN_DB)? {
            return Err(Error::InvalidStore);
        }
        for (pragma, expected) in [
            ("PRAGMA page_size", 8192),
            ("PRAGMA synchronous", 2),
            ("PRAGMA fullfsync", 1),
            ("PRAGMA checkpoint_fullfsync", 1),
            ("PRAGMA cache_size", -2048),
        ] {
            if db.query_one(pragma, [], |row| row.get::<_, i64>(0))? != expected {
                return Err(Error::InvalidStore);
            }
        }

        if create {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE profile (
                    id INTEGER PRIMARY KEY CHECK(id=1),
                    tag BLOB NOT NULL CHECK(length(tag)=32)
                 ) STRICT;
                 CREATE TABLE messages (
                    position INTEGER PRIMARY KEY CHECK(position>0),
                    peer BLOB NOT NULL CHECK(length(peer)=32),
                    lookup BLOB NOT NULL UNIQUE CHECK(length(lookup)=32),
                    sealed BLOB NOT NULL CHECK(length(sealed)>0)
                 ) STRICT;
                 CREATE INDEX conversation ON messages(peer, position);",
            )?;
            tx.execute("INSERT INTO profile VALUES(1, ?1)", [profile])?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        }
        let tag: Tag = db.query_one("SELECT tag FROM profile WHERE id=1", [], |row| row.get(0))?;
        if tag != profile {
            return Err(Error::WrongProfile);
        }
        Ok(Self { db, protection })
    }

    fn insert(&mut self, key: Key, text: &str) -> Result<Option<String>, Error> {
        validate::<()>(text).map_err(|_| Error::InvalidEntry)?;
        if text.len() > MAX_STORED_TEXT {
            return Err(Error::InvalidEntry);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let protection = &self.protection;
        if let Some((_, entry)) = lookup(&tx, protection, key)? {
            tx.commit()?;
            return Ok(Some(entry.text));
        }

        // Reserve the order under the writer lock so it can be authenticated
        // together with the entry, without a second write.
        let last: i64 = tx.query_one(
            "SELECT coalesce(max(position), 0) FROM messages",
            [],
            |row| row.get(0),
        )?;
        let position = last.checked_add(1).ok_or(Error::InvalidStore)?;
        let entry = Entry {
            key,
            text: text.to_owned(),
            confirmation: None,
        };
        let sealed = seal(protection, position, &entry)?;
        let changed = tx.execute(
            "INSERT INTO messages(position,peer,lookup,sealed) VALUES(?1,?2,?3,?4)",
            params![
                position,
                protection.peer_tag(key.peer())?,
                protection.key_tag(key)?,
                sealed
            ],
        )?;
        if changed != 1 {
            return Err(Error::InvalidStore);
        }
        tx.commit()?;
        Ok(None)
    }
}

fn seal(p: &impl RecordProtection, position: i64, entry: &Entry) -> Result<Vec<u8>, Error> {
    let sealed = p.seal(position, entry)?;
    if sealed.is_empty() || sealed.len() > MAX_RECORD_BYTES {
        return Err(Error::InvalidEntry);
    }
    Ok(sealed)
}

fn decode(p: &impl RecordProtection, row: &rusqlite::Row<'_>) -> Result<(i64, Entry), Error> {
    let position: i64 = row.get(0)?;
    let peer: Tag = row.get(1)?;
    let lookup: Tag = row.get(2)?;
    let sealed: &[u8] = row.get_ref(3)?.as_blob().map_err(|_| Error::InvalidEntry)?;
    if position <= 0 || sealed.is_empty() || sealed.len() > MAX_RECORD_BYTES {
        return Err(Error::InvalidEntry);
    }
    let entry = p.open(position, sealed)?;
    if entry.text.len() > MAX_STORED_TEXT
        || entry.text.trim().is_empty()
        || p.peer_tag(entry.key.peer())? != peer
        || p.key_tag(entry.key)? != lookup
        || (matches!(entry.key, Key::Incoming(_)) && entry.confirmation.is_some())
    {
        return Err(Error::InvalidEntry);
    }
    Ok((position, entry))
}

fn lookup(
    db: &Connection,
    p: &impl RecordProtection,
    key: Key,
) -> Result<Option<(i64, Entry)>, Error> {
    let mut statement =
        db.prepare("SELECT position, peer, lookup, sealed FROM messages WHERE lookup=?1")?;
    let mut rows = statement.query([p.key_tag(key)?])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let pair = decode(p, row)?;
    if pair.1.key != key || rows.next()?.is_some() {
        return Err(Error::InvalidEntry);
    }
    Ok(Some(pair))
}

impl<P: RecordProtection> History for SqliteHistory<P> {
    type Error = Error;
    type Cursor = Cursor;

    fn insert_outgoing(&mut self, key: MessageKey, text: &str) -> Result<bool, Error> {
        Ok(self.insert(Key::Outgoing(key), text)?.is_none())
    }

    fn insert_incoming(&mut self, key: IncomingKey, text: &str) -> Result<Option<String>, Error> {
        self.insert(Key::Incoming(key), text)
    }

    fn save_confirmation(&mut self, key: MessageKey) -> Result<(), Error> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (position, mut entry) =
            lookup(&tx, &self.protection, Key::Outgoing(key))?.ok_or(Error::MissingOutgoing)?;
        match entry.confirmation {
            Some(stored) if stored != key => return Err(Error::MismatchedReceipt),
            Some(_) => (),
            None => {
                entry.confirmation = Some(key);
                let sealed = seal(&self.protection, position, &entry)?;
                if tx.execute(
                    "UPDATE messages SET sealed=?1 WHERE position=?2",
                    params![sealed, position],
                )? != 1
                {
                    return Err(Error::InvalidStore);
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn find(&self, key: Key) -> Result<Option<Entry>, Error> {
        Ok(lookup(&self.db, &self.protection, key)?.map(|(_, entry)| entry))
    }

    fn page(&mut self, peer: PeerId, before: Option<&Cursor>) -> Result<Page<Cursor>, Error> {
        let profile = self.protection.profile_tag()?;
        let end = match before {
            Some(cursor) if cursor.profile != profile || cursor.peer != peer => {
                return Err(Error::InvalidCursor);
            }
            Some(cursor) => cursor.before - 1,
            None => i64::MAX,
        };
        let mut statement = self.db.prepare(
            "SELECT position, peer, lookup, sealed FROM messages
             WHERE peer=?1 AND position<=?2 ORDER BY position DESC LIMIT ?3",
        )?;
        let mut rows = statement.query(params![
            self.protection.peer_tag(peer)?,
            end,
            (PAGE_SIZE + 1) as i64
        ])?;
        let mut entries = Vec::with_capacity(PAGE_SIZE);
        let mut older = None;
        let mut last = None;
        while let Some(row) = rows.next()? {
            if entries.len() == PAGE_SIZE {
                older = Some(Cursor {
                    profile,
                    peer,
                    before: last.ok_or(Error::InvalidStore)?,
                });
                break;
            }
            // The position remains usable even if the body cannot be opened.
            let position: i64 = row.get(0)?;
            if position <= 0 || last.is_some_and(|prev| position >= prev) {
                return Err(Error::InvalidStore);
            }
            last = Some(position);
            entries.push(match decode(&self.protection, row) {
                Ok((_, entry)) if entry.key.peer() == peer => Ok(entry),
                Ok(_) | Err(Error::InvalidEntry) => Err(Unreadable),
                Err(error) => return Err(error),
            });
        }
        entries.reverse();
        Ok(Page { entries, older })
    }
}
