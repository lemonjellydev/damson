use damson_core::history::{Content, Entry, History, Key, PAGE_SIZE, Page};
use damson_core::sqlite::{Error, ProtectionError, RecordProtection, SqliteHistory, Tag};
use damson_core::{
    Delivery, IncomingKey, InsertRecovery, MessageError, MessageKey, Outgoing, PeerId, receive,
    reconcile_insert,
};
use rusqlite::Connection;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

#[cfg(feature = "encrypted-history")]
#[path = "history/encrypted.rs"]
mod encrypted;

#[cfg(feature = "encrypted-history")]
#[path = "history/files.rs"]
mod files;

#[cfg(feature = "encrypted-history")]
#[path = "history/outbox.rs"]
mod outbox;

#[cfg(feature = "encrypted-history")]
#[path = "history/social.rs"]
mod social;

const A: PeerId = PeerId(1);
const B: PeerId = PeerId(2);
const ID: u128 = u128::MAX;
const MARKER: &str = "first message \u{1f3ae} #841276";
const SENT: MessageKey = MessageKey {
    recipient: B,
    message: ID,
};
const RECEIVED: IncomingKey = IncomingKey {
    sender: B,
    message: ID,
};

struct Location(PathBuf);

impl Location {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "damson-history-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let builder = &mut fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path).unwrap();
        Self(path.join("store"))
    }

    fn store(&self, fixture: Fixtures) -> SqliteHistory<Fixtures> {
        SqliteHistory::create(&self.0, fixture).unwrap()
    }

    fn raw(&self) -> Connection {
        Connection::open_with_flags(
            self.0.join("history.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .unwrap()
    }

    fn check_bytes(&self) {
        let files = fs::read_dir(&self.0).unwrap();
        let mut saw_database = false;
        for file in files {
            let item = file.unwrap();
            assert!(item.file_type().unwrap().is_file());
            saw_database |= item.file_name() == "history.sqlite";
            let data = fs::read(item.path()).unwrap();
            assert!(!data.windows(MARKER.len()).any(|x| x == MARKER.as_bytes()));
        }
        assert!(saw_database);
    }
}

impl Drop for Location {
    fn drop(&mut self) {
        if self.0.is_dir() && !self.0.is_symlink() {
            for name in [
                "history.sqlite",
                "history.sqlite-wal",
                "history.sqlite-shm",
                "history.sqlite-journal",
            ] {
                let file = self.0.join(name);
                if file.is_file() && !file.is_symlink() {
                    fs::remove_file(file).unwrap();
                }
            }
            fs::remove_dir(&self.0).unwrap();
        }
        fs::remove_dir(self.0.parent().unwrap()).unwrap();
    }
}

// A fixed catalog of synthetic records. Only a fixture number goes to SQLite.
// This exercises the protection boundary without implementing cryptography.
struct Fixtures {
    owner: u8,
    locked: Arc<AtomicBool>,
    catalog: Vec<(i64, Entry)>,
}

impl Fixtures {
    fn new(owner: u8) -> Self {
        let mut catalog = Vec::new();
        let mut row = |position, key, text: &str, confirmation| {
            catalog.push((
                position,
                Entry {
                    key,
                    content: Content::Text(text.to_owned()),
                    answers: None,
                    confirmation,
                },
            ));
        };
        row(1, Key::Outgoing(SENT), MARKER, None);
        row(1, Key::Outgoing(SENT), MARKER, Some(SENT));
        row(
            1,
            Key::Outgoing(SENT),
            MARKER,
            Some(MessageKey {
                recipient: A,
                ..SENT
            }),
        );
        row(1, Key::Incoming(RECEIVED), MARKER, None);
        row(2, Key::Incoming(RECEIVED), "reply", None);
        row(
            1,
            Key::Incoming(IncomingKey {
                sender: A,
                message: ID,
            }),
            MARKER,
            None,
        );
        let reply = MessageKey {
            recipient: A,
            message: ID,
        };
        row(2, Key::Outgoing(reply), "reply", None);
        row(2, Key::Outgoing(reply), "reply", Some(reply));
        Self {
            owner,
            catalog,
            locked: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl RecordProtection for Fixtures {
    fn profile_tag(&self) -> Result<Tag, ProtectionError> {
        if self.locked.load(Ordering::Relaxed) {
            return Err(ProtectionError::Unavailable);
        }
        Ok([self.owner; 32])
    }
    fn peer_tag(&self, peer: PeerId) -> Result<Tag, ProtectionError> {
        let mut tag = self.profile_tag()?;
        tag[1] = u8::try_from(peer.0).unwrap();
        Ok(tag)
    }
    fn key_tag(&self, key: Key) -> Result<Tag, ProtectionError> {
        let mut tag = self.peer_tag(key.peer())?;
        let id = match key {
            Key::Incoming(k) => k.message,
            Key::Outgoing(k) => {
                tag[2] = 128;
                k.message
            }
        };
        tag[16..].copy_from_slice(&id.to_be_bytes());
        Ok(tag)
    }
    fn seal(&self, position: i64, entry: &Entry) -> Result<Vec<u8>, ProtectionError> {
        let index = self
            .catalog
            .iter()
            .position(|(order, item)| *order == position && item == entry)
            .ok_or(ProtectionError::InvalidRecord)?;
        Ok(vec![self.owner, u8::try_from(index).unwrap()])
    }
    fn open(&self, position: i64, sealed: &[u8]) -> Result<Entry, ProtectionError> {
        let [owner, index] = sealed else {
            return Err(ProtectionError::InvalidRecord);
        };
        let (order, entry) = self
            .catalog
            .get(*index as usize)
            .ok_or(ProtectionError::InvalidRecord)?;
        if *owner != self.owner || *order != position {
            return Err(ProtectionError::InvalidRecord);
        }
        Ok(entry.clone())
    }
}

fn readable<C>(page: Page<C>) -> Vec<Entry> {
    page.entries.into_iter().map(Result::unwrap).collect()
}

#[test]
fn profiles_reopen_in_order_after_a_lost_receipt() {
    let a = Location::new();
    let b = Location::new();
    let mut left = a.store(Fixtures::new(1));
    let mut right = b.store(Fixtures::new(2));
    let mut sent =
        Outgoing::start(SENT, MARKER, |key, text| left.insert_outgoing(key, text)).unwrap();
    a.check_bytes();
    let lost = receive(A, ID, MARKER, |key, text| right.insert_incoming(key, text)).unwrap();
    assert!(lost.is_new);
    sent.attempt_ended();
    let reply = MessageKey {
        recipient: A,
        message: ID,
    };
    let mut back =
        Outgoing::start(reply, "reply", |key, text| right.insert_outgoing(key, text)).unwrap();
    let receipt = receive(B, ID, "reply", |key, text| left.insert_incoming(key, text)).unwrap();
    assert!(
        back.confirm(A, receipt.receipt, |key| right.save_confirmation(key))
            .unwrap()
    );
    assert!(matches!(
        left.save_confirmation(reply),
        Err(Error::MissingOutgoing)
    ));
    assert!(readable(left.page(A, None).unwrap()).is_empty());
    a.check_bytes();
    b.check_bytes();
    drop((left, right));
    let mut left = SqliteHistory::open(&a.0, Fixtures::new(1)).unwrap();
    let mut right = SqliteHistory::open(&b.0, Fixtures::new(2)).unwrap();
    let page = readable(left.page(B, None).unwrap());
    assert_eq!(page.len(), 2);
    assert!(page[0].key == Key::Outgoing(SENT));
    assert_eq!(page[0].text().unwrap(), MARKER);
    assert_eq!(
        page[0].restore_outgoing().unwrap().unwrap().status(),
        Delivery::Unconfirmed
    );
    assert!(page[1].key == Key::Incoming(RECEIVED));
    assert!(page[1].restore_outgoing().unwrap().is_none());
    let other = readable(right.page(A, None).unwrap());
    assert_eq!(other.len(), 2);
    assert_eq!(
        other[1].restore_outgoing().unwrap().unwrap().status(),
        Delivery::Delivered
    );
    assert!(
        !receive(A, ID, MARKER, |k, t| right.insert_incoming(k, t))
            .unwrap()
            .is_new
    );
    assert_eq!(
        receive(A, ID, "different", |k, t| right.insert_incoming(k, t)),
        Err(MessageError::IdConflict)
    );
    assert!(!left.insert_outgoing(SENT, MARKER).unwrap());
    assert!(!left.insert_outgoing(SENT, "different").unwrap());
    assert_eq!(readable(right.page(A, None).unwrap()).len(), 2);
    assert_eq!(readable(left.page(B, None).unwrap()).len(), 2);
    a.check_bytes();
}

#[test]
fn failed_protection_rolls_back_without_authorizing_delivery() {
    let directory = Location::new();
    let mut fixture = Fixtures::new(1);
    fixture.catalog.truncate(1);
    let mut store = directory.store(fixture);
    // There is no matching protected record in the catalog.
    assert_eq!(
        receive(B, ID, MARKER, |k, t| store.insert_incoming(k, t)),
        Err(MessageError::Storage(Error::InvalidEntry))
    );
    assert!(readable(store.page(B, None).unwrap()).is_empty());
    let mut sent = Outgoing::start(SENT, MARKER, |k, t| store.insert_outgoing(k, t)).unwrap();
    assert_eq!(
        sent.confirm(B, ID, |k| store.save_confirmation(k)),
        Err(Error::InvalidEntry)
    );
    assert_eq!(sent.status(), Delivery::Unconfirmed);
    drop(store);
    let store = SqliteHistory::open(&directory.0, Fixtures::new(1)).unwrap();
    assert!(
        store
            .find(Key::Outgoing(SENT))
            .unwrap()
            .unwrap()
            .confirmation
            .is_none()
    );
    assert_eq!(
        reconcile_insert(SENT, MARKER, |key| store
            .find(Key::Outgoing(key))
            .map(|row| row.map(|entry| entry.text().unwrap().to_owned()))),
        Ok(InsertRecovery::Committed)
    );
}

#[test]
fn pagination_is_scoped_and_stable_across_new_arrivals() {
    let directory = Location::new();
    let mut fixture = Fixtures::new(1);
    let key = |message: u128| IncomingKey {
        sender: if message.is_multiple_of(2) { A } else { B },
        message,
    };
    let last = 2 * PAGE_SIZE as u128 + 9;
    for id in 1..=last {
        fixture.catalog.push((
            id as i64,
            Entry {
                key: Key::Incoming(key(id)),
                content: Content::Text(id.to_string()),
                answers: None,
                confirmation: None,
            },
        ));
    }
    let mut store = directory.store(fixture);
    for id in 1..last {
        store.insert_incoming(key(id), &id.to_string()).unwrap();
    }
    let page = store.page(B, None).unwrap();
    assert_eq!(page.entries.len(), PAGE_SIZE);
    for (i, e) in page.entries.iter().enumerate() {
        assert_eq!(e.as_ref().unwrap().text().unwrap(), (9 + 2 * i).to_string());
    }
    let first = page.older.as_ref();
    assert!(first.is_some());
    store.insert_incoming(key(last), &last.to_string()).unwrap();
    let older = store.page(B, first).unwrap();
    assert!(older.older.is_none());
    assert_eq!(
        readable(older)
            .iter()
            .map(|e| e.text().unwrap())
            .collect::<Vec<_>>(),
        ["1", "3", "5", "7"]
    );
    assert!(matches!(store.page(A, first), Err(Error::InvalidCursor)));
    // A changed peer on either side of the page boundary must not hide a gap.
    let raw = directory.raw();
    raw.execute(
        "UPDATE messages SET peer=zeroblob(32) WHERE position=11",
        [],
    )
    .unwrap();
    raw.execute(
        "UPDATE message_keys SET peer=zeroblob(32) WHERE position=9",
        [],
    )
    .unwrap();
    let boundary = store.ordered_page(B, None).unwrap();
    assert_eq!(boundary.rows[0].0, 11);
    assert!(boundary.rows[0].1.is_err());
    let older = store.ordered_page(B, boundary.older.as_ref()).unwrap();
    assert_eq!(older.rows[4].0, 9);
    assert!(older.rows[4].1.is_err());
    raw.execute(
        "UPDATE messages SET peer=(SELECT peer FROM messages WHERE position=1) WHERE position=11",
        [],
    )
    .unwrap();
    raw.execute("UPDATE message_keys SET peer=(SELECT peer FROM messages WHERE position=1) WHERE position=9",[]).unwrap();
    let elsewhere = Location::new();
    let mut other = elsewhere.store(Fixtures::new(2));
    assert!(matches!(other.page(B, first), Err(Error::InvalidCursor)));

    // The oldest row in the first page is unreadable. It is still a valid boundary.
    directory
        .raw()
        .execute(
            "UPDATE messages SET sealed=zeroblob(1) WHERE position=11",
            [],
        )
        .unwrap();
    let damaged = store.page(B, None).unwrap();
    assert!(damaged.entries[0].is_err());
    let remaining = readable(store.page(B, damaged.older.as_ref()).unwrap());
    assert_eq!(remaining.len(), 5);
    assert_eq!(remaining.last().unwrap().text().unwrap(), "9");
}

#[test]
fn unavailable_keys_never_look_like_missing_history() {
    let directory = Location::new();
    let fixtures = Fixtures::new(1);
    let locked = fixtures.locked.clone();
    let mut store = directory.store(fixtures);
    store.insert_outgoing(SENT, MARKER).unwrap();
    locked.store(true, Ordering::Relaxed);
    assert!(matches!(
        store.find(Key::Outgoing(SENT)),
        Err(Error::Unavailable)
    ));
    assert!(matches!(store.page(B, None), Err(Error::Unavailable)));
    assert_eq!(store.save_confirmation(SENT), Err(Error::Unavailable));
    assert_eq!(
        store.insert_incoming(RECEIVED, "reply"),
        Err(Error::Unavailable)
    );
    locked.store(false, Ordering::Relaxed);
    let page = readable(store.page(B, None).unwrap());
    assert_eq!(page.len(), 1);
    assert!(page[0].confirmation.is_none());
}

#[test]
fn concurrent_arrivals_commit_one_copy() {
    let directory = Location::new();
    let first = directory.store(Fixtures::new(1));
    let second = SqliteHistory::open(&directory.0, Fixtures::new(1)).unwrap();
    let gate = Arc::new(Barrier::new(2));
    let jobs = [first, second].map(|mut store| {
        let gate = gate.clone();
        std::thread::spawn(move || {
            gate.wait();
            receive(B, ID, MARKER, |k, t| store.insert_incoming(k, t))
                .unwrap()
                .is_new
        })
    });
    let flags = jobs.map(|job| job.join().unwrap());
    assert_ne!(flags[0], flags[1]);
    let mut store = SqliteHistory::open(&directory.0, Fixtures::new(1)).unwrap();
    assert_eq!(readable(store.page(B, None).unwrap()).len(), 1);
}

#[test]
fn inconsistent_reservation_blocks_delivery_without_hiding_other_messages() {
    let dir = Location::new();
    let mut store = dir.store(Fixtures::new(1));
    store.insert_outgoing(SENT, MARKER).unwrap();
    store.insert_incoming(RECEIVED, "reply").unwrap();
    let raw = dir.raw();
    raw.execute("UPDATE message_keys SET position=3 WHERE position=1", [])
        .unwrap();
    assert_eq!(store.save_confirmation(SENT), Err(Error::DamagedRecord));
    raw.execute("DELETE FROM message_keys WHERE position=3", [])
        .unwrap();
    assert!(matches!(
        store.find(Key::Outgoing(SENT)),
        Err(Error::DamagedRecord)
    ));
    assert_eq!(store.save_confirmation(SENT), Err(Error::DamagedRecord));
    let page = store.page(B, None).unwrap();
    assert!(page.entries[0].is_err());
    assert_eq!(page.entries[1].as_ref().unwrap().text().unwrap(), "reply");
}

#[test]
fn exhausted_position_counter_preserves_existing_history() {
    let dir = Location::new();
    let mut store = dir.store(Fixtures::new(1));
    store.insert_outgoing(SENT, MARKER).unwrap();
    let raw = dir.raw();
    raw.execute("UPDATE profile SET last_position=?1", [i64::MAX])
        .unwrap();
    assert!(matches!(
        store.insert_incoming(RECEIVED, "reply"),
        Err(Error::Database(_))
    ));
    assert!(store.find(Key::Incoming(RECEIVED)).unwrap().is_none());
    assert_eq!(
        readable(store.page(B, None).unwrap())[0].text().unwrap(),
        MARKER
    );
    assert_eq!(
        raw.query_one("SELECT last_position FROM profile", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        i64::MAX
    );
}

#[test]
fn failed_message_write_rolls_back_its_reservation() {
    let dir = Location::new();
    let mut store = dir.store(Fixtures::new(1));
    let raw = dir.raw();
    raw.execute("CREATE UNIQUE INDEX one_per_peer ON messages(peer)", [])
        .unwrap();
    store.insert_outgoing(SENT, MARKER).unwrap();
    assert!(matches!(
        store.insert_incoming(RECEIVED, "reply"),
        Err(Error::Database(_))
    ));
    assert!(store.find(Key::Incoming(RECEIVED)).unwrap().is_none());
    raw.execute("DROP INDEX one_per_peer", []).unwrap();
    assert_eq!(store.insert_incoming(RECEIVED, "reply"), Ok(None));
}

#[test]
fn wrong_profile_missing_store_and_other_versions_are_not_reinitialized() {
    let directory = Location::new();
    assert!(SqliteHistory::open(&directory.0, Fixtures::new(1)).is_err());
    assert!(!directory.0.exists());
    let mut store = directory.store(Fixtures::new(1));
    assert!(store.insert_outgoing(SENT, MARKER).unwrap());
    drop(store);
    assert!(matches!(
        SqliteHistory::create(&directory.0, Fixtures::new(1)),
        Err(Error::Directory(_))
    ));
    assert!(matches!(
        SqliteHistory::open(&directory.0, Fixtures::new(2)),
        Err(Error::WrongProfile)
    ));
    let raw = directory.raw();
    raw.pragma_update(None, "user_version", 1).unwrap();
    assert!(matches!(
        SqliteHistory::open(&directory.0, Fixtures::new(1)),
        Err(Error::OlderSchema)
    ));
    assert_eq!(
        raw.query_one("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    raw.pragma_update(None, "user_version", 999).unwrap();
    assert!(matches!(
        SqliteHistory::open(&directory.0, Fixtures::new(1)),
        Err(Error::NewerSchema)
    ));
    assert_eq!(
        raw.query_one("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        999
    );
    assert_eq!(
        raw.query_one("SELECT count(*) FROM messages", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn a_mismatched_confirmation_surfaces_without_erasing_the_message() {
    let directory = Location::new();
    let mut store = directory.store(Fixtures::new(1));
    store.insert_outgoing(SENT, MARKER).unwrap();
    let raw = directory.raw();
    raw.execute("UPDATE messages SET sealed=?1", [vec![1u8, 2]])
        .unwrap();
    let page = readable(store.page(B, None).unwrap());
    assert_eq!(page[0].text().unwrap(), MARKER);
    assert!(page[0].restore_outgoing().is_err());
    assert_eq!(store.save_confirmation(SENT), Err(Error::MismatchedReceipt));
    raw.execute("UPDATE messages SET sealed=?1", [vec![255u8]])
        .unwrap();
    assert!(matches!(
        store.find(Key::Outgoing(SENT)),
        Err(Error::DamagedRecord)
    ));
    assert!(store.page(B, None).unwrap().entries[0].is_err());
}

#[test]
fn changing_an_index_or_record_position_fails_closed() {
    let directory = Location::new();
    let mut store = directory.store(Fixtures::new(1));
    store.insert_outgoing(SENT, MARKER).unwrap();
    let raw = directory.raw();
    raw.execute("UPDATE messages SET position=2", []).unwrap();
    assert!(store.page(B, None).unwrap().entries[0].is_err());
    raw.execute("UPDATE messages SET position=1,peer=zeroblob(32)", [])
        .unwrap();
    assert!(matches!(
        store.find(Key::Outgoing(SENT)),
        Err(Error::DamagedRecord)
    ));
}

#[test]
fn committed_history_survives_exit_without_closing_the_connection() {
    const CHILD: &str = "DAMSON_CRASH_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let root = std::env::current_dir().unwrap();
        assert_eq!(
            root.parent().unwrap(),
            std::env::temp_dir().canonicalize().unwrap()
        );
        let path = root.join("store");
        let mut store = SqliteHistory::create(&path, Fixtures::new(1)).unwrap();
        store.insert_outgoing(SENT, MARKER).unwrap();
        store.save_confirmation(SENT).unwrap();
        store.insert_incoming(RECEIVED, "reply").unwrap();
        // Flush a change that should never become visible without a commit.
        let interrupted = Connection::open(path.join("history.sqlite")).unwrap();
        interrupted
            .execute_batch("BEGIN IMMEDIATE; DELETE FROM messages;")
            .unwrap();
        interrupted.cache_flush().unwrap();
        // Skip all Rust destructors, including SQLite's close and checkpoint.
        std::process::exit(73);
    }
    let store_dir = Location::new();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "committed_history_survives_exit_without_closing_the_connection",
        ])
        .env(CHILD, "1")
        .current_dir(store_dir.0.parent().unwrap())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    assert!(
        store_dir
            .0
            .join("history.sqlite-wal")
            .metadata()
            .unwrap()
            .len()
            > 0
    );
    store_dir.check_bytes();
    let mut recovered = SqliteHistory::open(&store_dir.0, Fixtures::new(1)).unwrap();
    let entries = readable(recovered.page(B, None).unwrap());
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].confirmation, Some(SENT));
    assert_eq!(entries[1].text().unwrap(), "reply");
    recovered.save_confirmation(SENT).unwrap();
    assert!(!recovered.insert_outgoing(SENT, MARKER).unwrap());
}

#[test]
fn damaged_record_does_not_hide_the_newer_reply() {
    let dir = Location::new();
    let mut store = dir.store(Fixtures::new(1));
    store.insert_outgoing(SENT, MARKER).unwrap();
    dir.raw()
        .execute("UPDATE messages SET sealed=?1", [vec![255u8]])
        .unwrap();
    store.insert_incoming(RECEIVED, "reply").unwrap();
    let page = store.page(B, None).unwrap();
    assert_eq!(page.entries.len(), 2);
    assert!(page.entries[0].is_err());
    assert_eq!(page.entries[1].as_ref().unwrap().text().unwrap(), "reply");
    assert_eq!(
        store.insert_outgoing(SENT, MARKER),
        Err(Error::DamagedRecord)
    );
}

#[cfg(unix)]
#[test]
fn trusted_parent_alias_is_resolved_but_store_alias_is_rejected() {
    use std::os::unix::fs::symlink;
    let dir = Location::new();
    drop(dir.store(Fixtures::new(1)));
    let parent = dir.0.parent().unwrap();
    let linked = parent.join("alias");
    symlink(parent, &linked).unwrap();
    let via_parent = SqliteHistory::open(&linked.join("store"), Fixtures::new(1));
    fs::remove_file(&linked).unwrap();
    symlink(&dir.0, &linked).unwrap();
    let via_store = SqliteHistory::open(&linked, Fixtures::new(1));
    fs::remove_file(linked).unwrap();
    assert!(via_parent.is_ok());
    assert!(via_store.is_err());
}

#[test]
fn copied_payload_cannot_be_opened_in_another_profile() {
    let a = Location::new();
    let b = Location::new();
    let mut left = a.store(Fixtures::new(1));
    let mut right = b.store(Fixtures::new(2));
    left.insert_outgoing(SENT, MARKER).unwrap();
    right.insert_outgoing(SENT, MARKER).unwrap();
    let body: Vec<u8> = a
        .raw()
        .query_one("SELECT sealed FROM messages", [], |row| row.get(0))
        .unwrap();
    b.raw()
        .execute("UPDATE messages SET sealed=?1", [body])
        .unwrap();
    assert!(matches!(
        right.find(Key::Outgoing(SENT)),
        Err(Error::DamagedRecord)
    ));
    assert!(right.page(B, None).unwrap().entries[0].is_err());
    assert_eq!(
        left.find(Key::Outgoing(SENT))
            .unwrap()
            .unwrap()
            .text()
            .unwrap(),
        MARKER
    );
}

#[test]
fn an_interrupted_initialization_is_distinct_from_a_newer_format() {
    let path = Location::new();
    fs::create_dir(&path.0).unwrap();
    assert!(matches!(
        SqliteHistory::open(&path.0, Fixtures::new(1)),
        Err(Error::IncompleteStore)
    ));
    assert!(!path.0.join("history.sqlite").exists());
    drop(Connection::open(path.0.join("history.sqlite")).unwrap());
    assert!(matches!(
        SqliteHistory::open(&path.0, Fixtures::new(1)),
        Err(Error::IncompleteStore)
    ));
}

#[test]
fn a_busy_writer_cannot_confirm_until_the_receipt_commits() {
    let directory = Location::new();
    let mut store = directory.store(Fixtures::new(1));
    let mut sent =
        Outgoing::start(SENT, MARKER, |key, text| store.insert_outgoing(key, text)).unwrap();
    let lock = directory.raw();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(matches!(
        sent.confirm(B, ID, |key| store.save_confirmation(key)),
        Err(Error::Database(Some(rusqlite::ErrorCode::DatabaseBusy)))
    ));
    assert_eq!(sent.status(), Delivery::Unconfirmed);
    assert!(
        store
            .find(Key::Outgoing(SENT))
            .unwrap()
            .unwrap()
            .confirmation
            .is_none()
    );
    lock.execute_batch("ROLLBACK").unwrap();
    assert!(
        sent.confirm(B, ID, |key| store.save_confirmation(key))
            .unwrap()
    );
    assert_eq!(sent.status(), Delivery::Delivered);
    let reopened = SqliteHistory::open(&directory.0, Fixtures::new(1)).unwrap();
    assert_eq!(
        reopened
            .find(Key::Outgoing(SENT))
            .unwrap()
            .unwrap()
            .confirmation,
        Some(SENT)
    );
}

#[test]
fn rejected_text_and_damaged_history_have_different_errors() {
    let dir = Location::new();
    let mut store = dir.store(Fixtures::new(1));
    assert_eq!(store.insert_outgoing(SENT, "   "), Err(Error::InvalidText));
    assert_eq!(
        store.insert_incoming(RECEIVED, "\n"),
        Err(Error::InvalidText)
    );
    store.insert_outgoing(SENT, MARKER).unwrap();
    dir.raw().execute("DELETE FROM messages", []).unwrap();
    assert_eq!(
        store.insert_outgoing(SENT, MARKER),
        Err(Error::DamagedRecord)
    );
    assert_eq!(store.save_confirmation(SENT), Err(Error::DamagedRecord));
}

#[test]
fn stored_text_limits_apply_before_display_and_before_saving() {
    let directory = Location::new();
    let mut fixture = Fixtures::new(1);
    let invalid = "z".repeat(65537);
    let index = u8::try_from(fixture.catalog.len()).unwrap();
    fixture.catalog.push((
        1,
        Entry {
            key: Key::Outgoing(SENT),
            content: Content::Text(invalid.clone()),
            answers: None,
            confirmation: None,
        },
    ));
    let mut store = directory.store(fixture);
    assert_eq!(
        store.insert_outgoing(SENT, &invalid),
        Err(Error::InvalidText)
    );
    store.insert_outgoing(SENT, MARKER).unwrap();
    let raw = directory.raw();
    raw.execute("UPDATE messages SET sealed=?1", [vec![1, index]])
        .unwrap();
    assert!(store.page(B, None).unwrap().entries[0].is_err());
    raw.execute("UPDATE messages SET sealed=zeroblob(70000)", [])
        .unwrap();
    assert!(matches!(
        store.find(Key::Outgoing(SENT)),
        Err(Error::DamagedRecord)
    ));
}
