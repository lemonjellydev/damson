use super::encrypted::secret;
use super::{B, Location, MARKER, RECEIVED, SENT, readable};
use damson_core::file::{FileName, MAX_FILE_BYTES};
use damson_core::history::{Content, Entry, FileStatus, History, Key};
use damson_core::sqlite::{
    EncryptedRecords, Error, ProtectionError, RecordProtection, SqliteHistory,
};
use std::fs;

fn name() -> FileName {
    FileName::new("Confidential-3827.bin").unwrap()
}
fn check(entry: &Entry, expected: Key, size: u64, complete: bool) {
    assert!(entry.key == expected);
    assert!(entry.confirmation.is_none());
    assert!(entry.text().is_none());
    assert!(entry.restore_outgoing().unwrap().is_none());
    let Content::File(file) = &entry.content else {
        panic!("file replaced by text")
    };
    assert!(
        file.name == name()
            && file.size == size
            && file.status
                == if complete {
                    FileStatus::Complete
                } else {
                    FileStatus::Unconfirmed
                }
    );
}

#[test]
fn files_survive_reopening_without_paths_plaintext_or_false_confirmations() {
    let dir = Location::new();
    let key = secret();
    let records = || EncryptedRecords::new(&key).unwrap();
    let mut store = SqliteHistory::create(&dir.0, records()).unwrap();
    let sent = Key::Outgoing(SENT);
    let received = Key::Incoming(RECEIVED);
    store.save_draft(B, MARKER).unwrap();
    assert!(store.insert_file(sent, name(), MAX_FILE_BYTES).unwrap());
    assert!(store.insert_file(received, name(), 0).unwrap());
    assert!(!store.insert_file(received, name(), 1).unwrap());
    assert_eq!(store.draft(B).unwrap().as_deref(), Some(MARKER));
    assert_eq!(store.save_confirmation(SENT), Err(Error::MismatchedReceipt));
    assert_eq!(
        store.insert_incoming(RECEIVED, "reply"),
        Err(Error::InvalidEntry)
    );
    assert_eq!(
        store.insert_outgoing(SENT, "reply"),
        Err(Error::InvalidEntry)
    );
    assert_eq!(
        store.complete_file(sent, &name(), 0),
        Err(Error::MismatchedReceipt)
    );
    assert_eq!(
        store.complete_file(received, &FileName::new("other.bin").unwrap(), 0),
        Err(Error::MismatchedReceipt)
    );
    for (k, size) in [(sent, MAX_FILE_BYTES), (received, 0)] {
        check(&store.find(k).unwrap().unwrap(), k, size, false);
    }
    for _ in 0..2 {
        store.complete_file(received, &name(), 0).unwrap();
        assert_eq!(
            store.stop_file(received, &name(), 0),
            Err(Error::MismatchedReceipt)
        );
    }
    for pass in 0..=1 {
        for f in fs::read_dir(&dir.0).unwrap() {
            let bytes = fs::read(f.unwrap().path()).unwrap();
            let marker = name();
            let marker = marker.as_str().as_bytes();
            assert!(!bytes.windows(marker.len()).any(|part| part == marker));
        }
        drop(store);
        store = SqliteHistory::open(&dir.0, records()).unwrap();
        let page = readable(store.page(B, None).unwrap());
        assert_eq!(page.len(), 2);
        check(&page[0], sent, MAX_FILE_BYTES, pass == 1);
        check(&page[1], received, 0, true);
        assert!(store.locate(sent).unwrap().unwrap().0 == 1);
        assert!(store.locate(received).unwrap().unwrap().0 == 2);
        assert_eq!(store.draft(B).unwrap().as_deref(), Some(MARKER));
        store.complete_file(sent, &name(), MAX_FILE_BYTES).unwrap();
    }
}

#[test]
fn retaining_a_picture_upgrades_history_atomically_and_preserves_pending_text() {
    for queued_first in [false, true] {
        let dir = Location::new();
        let key = secret();
        let route = secret();
        let records = || EncryptedRecords::new(&key).unwrap();
        let mut store = SqliteHistory::create(&dir.0, records()).unwrap();
        let db = dir.raw();
        let version = || {
            db.query_one("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        let incoming = Key::Incoming(RECEIVED);
        assert!(store.insert_file(incoming, name(), 182).unwrap());
        if queued_first {
            assert!(store.enqueue(SENT, MARKER, &route).unwrap());
        }
        let original = if queued_first { 6 } else { 5 };
        assert_eq!(version(), original);
        // Sealing a zero-width picture must roll back the format change.
        assert!(store.retain_file(RECEIVED, &name(), 182, 0, 24).is_err());
        assert_eq!(version(), original);
        drop(store);
        let mut store = SqliteHistory::open(&dir.0, records()).unwrap();
        store.retain_file(RECEIVED, &name(), 182, 32, 24).unwrap();
        assert_eq!(version(), 7);
        if !queued_first {
            assert!(store.enqueue(SENT, MARKER, &route).unwrap());
        }
        drop(store);
        let mut store = SqliteHistory::open(&dir.0, records()).unwrap();
        assert!(store.retained_file(B, 1).is_ok());
        assert!(store.queued_text(SENT, &route).unwrap().is_some());
        store.discard_outbox(SENT.recipient).unwrap();
        assert!(store.queued_text(SENT, &route).unwrap().is_none());
        assert_eq!(version(), 7);
        db.pragma_update(None, "user_version", 6).unwrap();
        assert!(matches!(store.find(incoming), Err(Error::DamagedRecord)));
    }
}

#[test]
fn retained_copies_require_a_committed_incoming_record_for_the_same_contact() {
    let dir = Location::new();
    let key = secret();
    let records = || EncryptedRecords::new(&key).unwrap();
    let mut store = SqliteHistory::create(&dir.0, records()).unwrap();
    let incoming = Key::Incoming(RECEIVED);
    assert!(store.insert_file(incoming, name(), 182).unwrap());
    assert!(store.retained_file(B, 1).is_err());
    assert_eq!(
        store.retain_file(RECEIVED, &name(), 181, 640, 480),
        Err(Error::MismatchedReceipt)
    );
    for (width, height) in [(0, 1), (1, 0), (641, 1), (1, 481)] {
        assert!(
            store
                .retain_file(RECEIVED, &name(), 182, width, height)
                .is_err()
        );
    }
    for _ in 0..2 {
        store.retain_file(RECEIVED, &name(), 182, 640, 480).unwrap();
    }
    assert_eq!(
        store.retain_file(RECEIVED, &name(), 182, 320, 240),
        Err(Error::MismatchedReceipt)
    );
    assert_eq!(
        store.stop_file(incoming, &name(), 182),
        Err(Error::MismatchedReceipt)
    );
    assert_eq!(
        store.complete_file(incoming, &name(), 182),
        Err(Error::MismatchedReceipt)
    );
    assert!(store.insert_file(Key::Outgoing(SENT), name(), 182).unwrap());
    store
        .complete_file(Key::Outgoing(SENT), &name(), 182)
        .unwrap();
    drop(store);
    let store = SqliteHistory::open(&dir.0, records()).unwrap();
    let (id, file) = store.retained_file(B, 1).unwrap();
    assert!(
        id == RECEIVED
            && file.status
                == (FileStatus::Retained {
                    width: 640,
                    height: 480
                })
    );
    assert!(file.name == name() && file.size == 182);
    assert!(
        store
            .retained_file(damson_core::PeerId(B.0 ^ 1), 1)
            .is_err()
    );
    for wrong in [0, 2, 3, u64::MAX] {
        assert!(store.retained_file(B, wrong).is_err());
    }
}

#[test]
fn stops_survive_reopening_and_cannot_turn_into_receipts() {
    let dir = Location::new();
    let key = secret();
    let records = || EncryptedRecords::new(&key).unwrap();
    let mut store = SqliteHistory::create(&dir.0, records()).unwrap();
    let keys = [Key::Outgoing(SENT), Key::Incoming(RECEIVED)];
    for k in keys {
        assert!(store.insert_file(k, name(), 13).unwrap());
        assert_eq!(
            store.stop_file(k, &name(), 0),
            Err(Error::MismatchedReceipt)
        );
        check(&store.find(k).unwrap().unwrap(), k, 13, false);
        store.stop_file(k, &name(), 13).unwrap();
    }
    drop(store);
    let mut store = SqliteHistory::open(&dir.0, records()).unwrap();
    for k in keys {
        store.stop_file(k, &name(), 13).unwrap();
        assert_eq!(
            store.complete_file(k, &name(), 13),
            Err(Error::MismatchedReceipt)
        );
        let entry = store.find(k).unwrap().unwrap();
        assert!(entry.key == k && entry.confirmation.is_none());
        let Content::File(file) = entry.content else {
            panic!("expected file")
        };
        assert!(file.name == name() && file.size == 13 && file.status == FileStatus::Stopped);
    }
}

#[test]
fn only_a_successful_file_insert_changes_the_schema() {
    for old in [3, 4] {
        let dir = Location::new();
        let key = secret();
        let records = || EncryptedRecords::new(&key).unwrap();
        let mut store = SqliteHistory::create(&dir.0, records()).unwrap();
        store.insert_outgoing(SENT, MARKER).unwrap();
        let db = dir.raw();
        if old == 3 {
            db.execute_batch("DROP TABLE drafts; PRAGMA user_version=3;")
                .unwrap();
        }
        let version = || {
            db.query_one("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        let incoming = Key::Incoming(RECEIVED);
        assert!(!store.insert_file(Key::Outgoing(SENT), name(), 0).unwrap());
        assert_eq!(
            store.complete_file(Key::Outgoing(SENT), &name(), 0),
            Err(Error::MismatchedReceipt)
        );
        assert_eq!(
            store.insert_file(incoming, name(), MAX_FILE_BYTES + 1),
            Err(Error::InvalidEntry)
        );
        assert_eq!(version(), old);
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(store.insert_file(incoming, name(), 1).unwrap_err().busy());
        assert_eq!(version(), old);
        db.execute_batch("ROLLBACK").unwrap();
        // Fail after the schema update but before the row can be committed.
        db.execute("UPDATE profile SET last_position=?1", [i64::MAX])
            .unwrap();
        assert!(store.insert_file(incoming, name(), 1).is_err());
        assert_eq!(version(), old);
        db.execute("UPDATE profile SET last_position=1", [])
            .unwrap();
        drop(store);
        let mut store = SqliteHistory::open(&dir.0, records()).unwrap();
        assert!(store.insert_file(incoming, name(), 1).unwrap());
        assert_eq!(version(), 5);
        assert_eq!(
            store.find(Key::Outgoing(SENT)).unwrap().unwrap().text(),
            Some(MARKER)
        );
        store.save_draft(B, "reply").unwrap();
        assert_eq!(store.draft(B).unwrap().as_deref(), Some("reply"));
        db.pragma_update(None, "user_version", 4).unwrap();
        assert!(matches!(store.find(incoming), Err(Error::DamagedRecord)));
        assert!(store.page(B, None).unwrap().entries[1].is_err());
    }
}

#[test]
fn a_failed_completion_cannot_upgrade_a_pending_offer() {
    let dir = Location::new();
    let key = secret();
    let records = || EncryptedRecords::new(&key).unwrap();
    let mut store = SqliteHistory::create(&dir.0, records()).unwrap();
    let sent = Key::Outgoing(SENT);
    store.insert_file(sent, name(), 17).unwrap();
    let db = dir.raw();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(store.complete_file(sent, &name(), 17).unwrap_err().busy());
    db.execute_batch("ROLLBACK").unwrap();
    drop(store);
    let mut store = SqliteHistory::open(&dir.0, records()).unwrap();
    let mut entry = store.find(sent).unwrap().unwrap();
    check(&entry, sent, 17, false);
    entry.confirmation = Some(SENT);
    assert!(matches!(
        records().seal(1, &entry),
        Err(ProtectionError::InvalidRecord)
    ));
    db.execute("DELETE FROM messages", []).unwrap();
    assert_eq!(
        store.complete_file(sent, &name(), 17),
        Err(Error::DamagedRecord)
    );
    assert_eq!(
        store.insert_file(sent, name(), 17),
        Err(Error::DamagedRecord)
    );
    assert!(store.page(B, None).unwrap().entries[0].is_err());
}
