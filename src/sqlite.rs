//! SQLite history for one private profile directory.
//!
//! The caller supplies record protection. SQL sees opaque tags, sealed records,
//! sizes and local order. Callers must never accept arbitrary database paths.
//!
//! The schema reserves each lookup, peer and position separately in the same
//! transaction. A mismatch blocks reuse of the key. This detects one-sided
//! damage, but cannot detect removal of both records or a database rollback.
//! The first draft upgrades schema 3 to 4. The first file upgrades either to 5.
//! Schema 6 adds the outbox. The first retained picture requires schema 7,
//! including the outbox tables even if no text has been queued. The first
//! reply, reaction or read mark requires schema 8.
//! SQLite may still checkpoint the write-ahead log when the connection closes.

#[cfg(feature = "encrypted-history")]
mod drafts;
#[cfg(feature = "encrypted-history")]
mod files;
#[cfg(feature = "encrypted-history")]
mod outbox;
#[cfg(feature = "encrypted-history")]
mod protection;
#[cfg(feature = "encrypted-history")]
mod social;
#[cfg(feature = "encrypted-history")]
pub use protection::EncryptedRecords;
#[cfg(feature = "encrypted-history")]
pub use social::Reactions;

use crate::history::{Content, Entry, History, Key, PAGE_SIZE, Page, Unreadable};
use crate::{IncomingKey, MessageKey, PeerId, validate};
use rusqlite::config::DbConfig;
use rusqlite::limits::Limit;
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use std::fs;
use std::path::{Path, PathBuf};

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

    /// Return the updated sealed queue, or None for a message outside it.
    /// Providers that cannot authenticate a queue must refuse the transaction.
    #[cfg(feature = "encrypted-history")]
    fn acknowledge(
        &self,
        _key: MessageKey,
        _position: i64,
        _sealed: &[u8],
    ) -> Result<Option<Vec<u8>>, Error> {
        Err(Error::Unavailable)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Directory(std::io::ErrorKind),
    Database(Option<rusqlite::ErrorCode>),
    InvalidStore,
    IncompleteStore,
    OlderSchema,
    NewerSchema,
    WrongProfile,
    /// The submitted text is blank or exceeds the size limit.
    InvalidText,
    /// The protection provider could not produce a valid entry or tag.
    InvalidEntry,
    /// A stored record or its lookup is inconsistent. Do not retry or acknowledge it.
    DamagedRecord,
    InvalidCursor,
    MissingOutgoing,
    OutboxFull,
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
const DRAFT_SCHEMA: i64 = 4;
const FILE_SCHEMA: i64 = 5;
const RETAINED_SCHEMA: i64 = 7;
#[cfg(feature = "encrypted-history")]
const OUTBOX_SCHEMA: i64 = 6;
#[cfg(feature = "encrypted-history")]
const SOCIAL_SCHEMA: i64 = 8;
#[cfg(feature = "encrypted-history")]
const LATEST_SCHEMA: i64 = SOCIAL_SCHEMA;
#[cfg(not(feature = "encrypted-history"))]
const LATEST_SCHEMA: i64 = FILE_SCHEMA;
// Keep older records readable even if the limit on new transfers is lowered.
const MAX_STORED_FILE: u64 = 100_000_000;
const _: () = assert!(crate::file::MAX_FILE_BYTES <= MAX_STORED_FILE);

fn schema(db: &Connection) -> Result<i64, Error> {
    Ok(db.query_one("PRAGMA user_version", [], |row| row.get(0))?)
}

fn drafts_ready(db: &Connection) -> Result<bool, Error> {
    match schema(db)? {
        #[cfg(feature = "encrypted-history")]
        OUTBOX_SCHEMA | RETAINED_SCHEMA | SOCIAL_SCHEMA => Ok(true),
        DRAFT_SCHEMA | FILE_SCHEMA => Ok(true),
        3 => {
            let exists: bool = db.query_one(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='drafts' COLLATE NOCASE)",
                [],
                |row| row.get(0),
            )?;
            if exists {
                Err(Error::InvalidStore)
            } else {
                Ok(false)
            }
        }
        0 => Err(Error::IncompleteStore),
        1 | 2 => Err(Error::OlderSchema),
        version if version > LATEST_SCHEMA => Err(Error::NewerSchema),
        _ => Err(Error::InvalidStore),
    }
}

// Called inside the same transaction as creation or the first draft.
// An existing conversation remains readable if that upgrade cannot commit.
fn add_drafts(tx: &rusqlite::Transaction<'_>) -> Result<(), Error> {
    tx.execute_batch(
        "CREATE TABLE drafts (
             peer BLOB PRIMARY KEY CHECK(length(peer)=32),
             sealed BLOB NOT NULL CHECK(length(sealed)>0)
         ) STRICT, WITHOUT ROWID;",
    )?;
    tx.pragma_update(None, "user_version", DRAFT_SCHEMA)?;
    Ok(())
}

/// Stable local positions include damaged records and gaps between conversations.
pub struct OrderedPage {
    pub rows: Vec<(u64, Result<Entry, Unreadable>)>,
    pub older: Option<Cursor>,
}

impl Error {
    pub fn disk_full(&self) -> bool {
        matches!(
            self,
            Self::Database(Some(rusqlite::ErrorCode::DiskFull))
                | Self::Directory(std::io::ErrorKind::StorageFull)
        )
    }
    pub fn busy(&self) -> bool {
        matches!(
            self,
            Self::Database(Some(
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ))
        )
    }
}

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
        let builder = &mut fs::DirBuilder::new();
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
        // This fresh connection has no custom busy handler to release. Setting
        // the timeout in SQL avoids a dependency on sqlite3_set_clientdata.
        let timeout: i64 = db.query_one("PRAGMA busy_timeout=2000", [], |row| row.get(0))?;
        if timeout != 2000 {
            return Err(Error::InvalidStore);
        }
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
            drafts_ready(&db)?;
            #[cfg(feature = "encrypted-history")]
            {
                for (first, tables) in [
                    (OUTBOX_SCHEMA, ["outboxes", "outbox_tags"]),
                    (SOCIAL_SCHEMA, ["reactions", "social"]),
                ] {
                    let found: i64 = db.query_one(
                        "SELECT count(*) FROM sqlite_schema
                         WHERE name COLLATE NOCASE IN (?1, ?2) AND type='table'",
                        tables,
                        |row| row.get(0),
                    )?;
                    let expected = if schema(&db)? >= first { 2 } else { 0 };
                    if found != expected {
                        return Err(Error::InvalidStore);
                    }
                }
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
                    tag BLOB NOT NULL CHECK(length(tag)=32),
                    last_position INTEGER NOT NULL CHECK(last_position>=0)
                 ) STRICT;
                 CREATE TABLE message_keys (
                    lookup BLOB PRIMARY KEY CHECK(length(lookup)=32),
                    position INTEGER NOT NULL CHECK(position>0),
                    peer BLOB NOT NULL CHECK(length(peer)=32)
                 ) STRICT, WITHOUT ROWID;
                 CREATE INDEX reserved ON message_keys(peer, position);
                 CREATE TABLE messages (
                    position INTEGER PRIMARY KEY CHECK(position>0),
                    peer BLOB NOT NULL CHECK(length(peer)=32),
                    lookup BLOB NOT NULL UNIQUE CHECK(length(lookup)=32),
                    sealed BLOB NOT NULL CHECK(length(sealed)>0)
                 ) STRICT;
                 CREATE INDEX conversation ON messages(peer, position);",
            )?;
            tx.execute("INSERT INTO profile VALUES(1, ?1, 0)", [profile])?;
            add_drafts(&tx)?;
            tx.commit()?;
        }
        let tag: Tag = db.query_one("SELECT tag FROM profile WHERE id=1", [], |row| row.get(0))?;
        if tag != profile {
            return Err(Error::WrongProfile);
        }
        Ok(Self { db, protection })
    }

    fn insert(
        &mut self,
        key: Key,
        text: &str,
        answers: Option<Key>,
    ) -> Result<Option<String>, Error> {
        validate::<()>(text).map_err(|_| Error::InvalidText)?;
        if text.len() > MAX_STORED_TEXT {
            return Err(Error::InvalidText);
        }
        let prior = self.insert_entry(Entry {
            key,
            content: Content::Text(text.to_owned()),
            answers,
            confirmation: None,
        })?;
        match prior {
            None => Ok(None),
            Some(Content::Text(original)) => Ok(Some(original)),
            Some(Content::File(_)) => Err(Error::InvalidEntry),
        }
    }

    fn insert_entry(&mut self, entry: Entry) -> Result<Option<Content>, Error> {
        self.insert_with(entry, true, |_, _, _| Ok(()))
    }

    fn insert_with(
        &mut self,
        entry: Entry,
        consume_draft: bool,
        on_insert: impl FnOnce(&rusqlite::Transaction<'_>, &P, i64) -> Result<(), Error>,
    ) -> Result<Option<Content>, Error> {
        let key = entry.key;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let protection = &self.protection;
        if let Some((_, previous)) = lookup(&tx, protection, key)? {
            tx.commit()?;
            return Ok(Some(previous.content));
        }
        if let Some(answers) = entry.answers {
            if answers.peer() != key.peer() || answers == key {
                return Err(Error::InvalidEntry);
            }
            #[cfg(not(feature = "encrypted-history"))]
            return Err(Error::Unavailable);
            #[cfg(feature = "encrypted-history")]
            social::ensure_tables(&tx)?;
        }
        let file = matches!(entry.content, Content::File(_));
        if file {
            if !drafts_ready(&tx)? {
                add_drafts(&tx)?;
            }
            // Make older readers stop at open rather than show broken text.
            if schema(&tx)? < FILE_SCHEMA {
                tx.pragma_update(None, "user_version", FILE_SCHEMA)?;
            }
        }

        // A missing message must not free its position. Advance the counter
        // in this transaction so a failed insert leaves no gap.
        let position: i64 = tx.query_one(
            "UPDATE profile SET last_position=last_position+1
             WHERE id=1 AND tag=?1 AND last_position>=0 AND last_position<?2
             RETURNING last_position",
            params![protection.profile_tag()?, i64::MAX],
            |row| row.get(0),
        )?;
        let sealed = seal(protection, position, &entry)?;
        let tag = protection.key_tag(key)?;
        if tx.execute(
            "INSERT INTO message_keys(position,lookup,peer) VALUES(?1,?2,?3)",
            params![position, tag, protection.peer_tag(key.peer())?],
        )? != 1
        {
            return Err(Error::InvalidStore);
        }
        if tx.execute(
            "INSERT INTO messages(position,peer,lookup,sealed) VALUES(?1,?2,?3,?4)",
            params![position, protection.peer_tag(key.peer())?, tag, sealed],
        )? != 1
        {
            return Err(Error::InvalidStore);
        }
        // Only a new outgoing text submitted from the composer consumes its draft.
        if consume_draft && !file && matches!(key, Key::Outgoing(_)) && drafts_ready(&tx)? {
            tx.execute(
                "DELETE FROM drafts WHERE peer=?1",
                [protection.peer_tag(key.peer())?],
            )?;
        }
        on_insert(&tx, protection, position)?;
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

fn decode(
    db: &Connection,
    p: &impl RecordProtection,
    row: &rusqlite::Row<'_>,
) -> Result<(i64, Entry), Error> {
    let position: i64 = row.get(0)?;
    let Some(peer) = row.get::<_, Option<Tag>>(1)? else {
        return Err(Error::DamagedRecord);
    };
    let lookup: Tag = row.get(2)?;
    let sealed: &[u8] = row
        .get_ref(3)?
        .as_blob()
        .map_err(|_| Error::DamagedRecord)?;
    let reserved: Option<i64> = row.get(4)?;
    if position <= 0
        || reserved != Some(position)
        || row.get::<_, Option<Tag>>(5)? != Some(peer)
        || sealed.is_empty()
        || sealed.len() > MAX_RECORD_BYTES
    {
        return Err(Error::DamagedRecord);
    }
    let entry = p.open(position, sealed).map_err(|error| match error {
        ProtectionError::InvalidRecord => Error::DamagedRecord,
        ProtectionError::Unavailable => Error::Unavailable,
    })?;
    let valid = match &entry.content {
        Content::Text(text) => {
            text.len() <= MAX_STORED_TEXT
                && !text.trim().is_empty()
                && (entry.answers.is_none() || schema(db)? > RETAINED_SCHEMA)
        }
        Content::File(file) => {
            let minimum = match file.status {
                crate::history::FileStatus::Retained { .. } => RETAINED_SCHEMA,
                _ => FILE_SCHEMA,
            };
            file.size <= MAX_STORED_FILE
                && entry.confirmation.is_none()
                && entry.answers.is_none()
                && (minimum..=LATEST_SCHEMA).contains(&schema(db)?)
        }
    };
    if !valid
        || p.peer_tag(entry.key.peer())? != peer
        || p.key_tag(entry.key)? != lookup
        || (matches!(entry.key, Key::Incoming(_)) && entry.confirmation.is_some())
    {
        return Err(Error::DamagedRecord);
    }
    Ok((position, entry))
}

fn lookup(
    db: &Connection,
    p: &impl RecordProtection,
    key: Key,
) -> Result<Option<(i64, Entry)>, Error> {
    // Read both indexes in one snapshot, even outside a write transaction.
    // Only absence from both can authorize a new insert.
    let mut statement = db.prepare(
        "SELECT m.position, m.peer, m.lookup, m.sealed, k.position, k.peer
         FROM (SELECT ?1 AS tag) AS wanted
         LEFT JOIN messages AS m ON m.lookup=wanted.tag
         LEFT JOIN message_keys AS k ON k.lookup=wanted.tag",
    )?;
    let mut rows = statement.query([p.key_tag(key)?])?;
    let row = rows.next()?.ok_or(Error::InvalidStore)?;
    if row.get::<_, Option<i64>>(0)?.is_none() {
        if row.get::<_, Option<i64>>(4)?.is_some() || rows.next()?.is_some() {
            return Err(Error::DamagedRecord);
        }
        return Ok(None);
    }
    let pair = decode(db, p, row)?;
    if pair.1.key != key || rows.next()?.is_some() {
        return Err(Error::DamagedRecord);
    }
    Ok(Some(pair))
}

impl<P: RecordProtection> History for SqliteHistory<P> {
    type Error = Error;
    type Cursor = Cursor;

    fn insert_outgoing(&mut self, key: MessageKey, text: &str) -> Result<bool, Error> {
        Ok(self.insert(Key::Outgoing(key), text, None)?.is_none())
    }

    fn insert_incoming(&mut self, key: IncomingKey, text: &str) -> Result<Option<String>, Error> {
        self.insert(Key::Incoming(key), text, None)
    }

    fn insert_reply(
        &mut self,
        key: IncomingKey,
        text: &str,
        answers: Key,
    ) -> Result<Option<String>, Error> {
        self.insert(Key::Incoming(key), text, Some(answers))
    }

    fn save_confirmation(&mut self, key: MessageKey) -> Result<(), Error> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (position, mut entry) =
            lookup(&tx, &self.protection, Key::Outgoing(key))?.ok_or(Error::MissingOutgoing)?;
        if matches!(entry.content, Content::File(_)) {
            return Err(Error::MismatchedReceipt);
        }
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
        #[cfg(feature = "encrypted-history")]
        outbox::acknowledge(&tx, &self.protection, key, position)?;
        tx.commit()?;
        Ok(())
    }

    fn find(&self, key: Key) -> Result<Option<Entry>, Error> {
        Ok(lookup(&self.db, &self.protection, key)?.map(|(_, entry)| entry))
    }

    fn page(&mut self, peer: PeerId, before: Option<&Cursor>) -> Result<Page<Cursor>, Error> {
        let page = self.ordered_page(peer, before)?;
        Ok(Page {
            entries: page.rows.into_iter().map(|(_, entry)| entry).collect(),
            older: page.older,
        })
    }
}

impl<P: RecordProtection> SqliteHistory<P> {
    /// Use the exact key when reconciling a send, never absence from a page.
    pub fn locate(&self, key: Key) -> Result<Option<(u64, Entry)>, Error> {
        Ok(lookup(&self.db, &self.protection, key)?.map(|(pos, entry)| (pos as u64, entry)))
    }

    /// Check both indexes so one-sided loss still leaves a visible gap.
    pub fn ordered_page(
        &self,
        peer: PeerId,
        before: Option<&Cursor>,
    ) -> Result<OrderedPage, Error> {
        let profile = self.protection.profile_tag()?;
        let end = match before {
            Some(cursor) if cursor.profile != profile || cursor.peer != peer => {
                return Err(Error::InvalidCursor);
            }
            Some(cursor) => cursor.before - 1,
            None => i64::MAX,
        };
        let mut statement = self.db.prepare(
            "WITH positions AS (
               SELECT position FROM messages WHERE peer=?1 AND position<=?2
               UNION
               SELECT position FROM message_keys WHERE peer=?1 AND position<=?2
               ORDER BY position DESC LIMIT ?3
             )
             SELECT p.position, m.peer, m.lookup, m.sealed, k.position, k.peer
             FROM positions p LEFT JOIN messages m ON m.position=p.position
             LEFT JOIN message_keys k ON k.lookup=m.lookup
             ORDER BY p.position DESC",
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
            entries.push((
                position as u64,
                match decode(&self.db, &self.protection, row) {
                    Ok((_, entry)) if entry.key.peer() == peer => Ok(entry),
                    Ok(_) | Err(Error::DamagedRecord) => Err(Unreadable),
                    Err(error) => return Err(error),
                },
            ));
        }
        entries.reverse();
        Ok(OrderedPage {
            rows: entries,
            older,
        })
    }
}
