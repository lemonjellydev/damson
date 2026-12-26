use super::encrypted::secret;
use super::{A, B, Location, MARKER, RECEIVED, SENT};
use damson_core::MessageKey;
use damson_core::file::FileName;
use damson_core::history::{History, Key};
use damson_core::sqlite::{EncryptedRecords, Error, SqliteHistory};

fn next(id: u128) -> MessageKey {
    MessageKey {
        message: id,
        ..SENT
    }
}

#[test]
fn retry_permission_survives_reopen_but_never_comes_from_history() {
    let dir = Location::new();
    let key = secret();
    let route = secret();
    let records = || EncryptedRecords::new(&key).unwrap();
    let mut store = SqliteHistory::create(&dir.0, records()).unwrap();
    assert!(store.insert_outgoing(next(1), MARKER).unwrap());
    assert!(store.insert_incoming(RECEIVED, MARKER).unwrap().is_none());
    store.save_draft(B, MARKER).unwrap();
    assert!(!store.enqueue(next(1), MARKER, &route).unwrap());
    assert_eq!(store.draft(B).unwrap().as_deref(), Some(MARKER));
    assert!(store.queued_text(next(1), &route).unwrap().is_none());
    assert!(store.enqueue(SENT, MARKER, &route).unwrap());
    assert!(store.draft(B).unwrap().is_none());
    assert!(store.enqueue(next(3), "second", &route).unwrap());
    store.save_draft(B, "newer draft").unwrap();
    assert!(!store.enqueue(SENT, "different", &route).unwrap());
    let file = Key::Outgoing(next(4));
    assert!(
        store
            .insert_file(file, FileName::new("x.txt").unwrap(), 3)
            .unwrap()
    );
    assert!(!store.enqueue(next(4), MARKER, &route).unwrap());
    let db = dir.raw();
    let version = || {
        db.query_one("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    assert_eq!(version(), 6);
    let sealed_size = || {
        db.query_one(
            "SELECT length(sealed)+length(mac) FROM outboxes JOIN outbox_tags USING(peer)",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    let size = sealed_size();
    drop(store);
    dir.check_bytes();
    let mut store = SqliteHistory::open(&dir.0, records()).unwrap();
    assert!(store.find(file).unwrap().is_some());
    assert_eq!(store.pending(B, &route).unwrap(), [SENT, next(3)]);
    assert!(store.pending(A, &route).unwrap().is_empty());
    assert!(
        store
            .queued_text(
                MessageKey {
                    recipient: A,
                    ..SENT
                },
                &route
            )
            .unwrap()
            .is_none()
    );
    for _ in 0..2 {
        let item = store.queued_text(SENT, &route).unwrap().unwrap();
        assert_eq!(item.key(), SENT);
        assert_eq!(item.text(), MARKER);
        assert!(
            store
                .find(Key::Outgoing(SENT))
                .unwrap()
                .unwrap()
                .confirmation
                .is_none()
        );
    }
    assert_eq!(
        store.save_confirmation(next(4)),
        Err(Error::MismatchedReceipt)
    );
    store.save_confirmation(next(3)).unwrap();
    assert_eq!(store.pending(B, &route).unwrap(), [SENT]);
    assert!(store.queued_text(next(3), &route).unwrap().is_none());
    store.save_confirmation(SENT).unwrap();
    store.save_confirmation(SENT).unwrap();
    drop(store);
    let mut store = SqliteHistory::open(&dir.0, records()).unwrap();
    assert_eq!(sealed_size(), size);
    assert!(store.pending(B, &route).unwrap().is_empty());
    assert!(store.queued_text(SENT, &route).unwrap().is_none());
    assert_eq!(
        store
            .find(Key::Outgoing(SENT))
            .unwrap()
            .unwrap()
            .confirmation,
        Some(SENT)
    );
    assert_eq!(store.draft(B).unwrap().as_deref(), Some("newer draft"));
    assert_eq!(store.page(B, None).unwrap().entries.len(), 5);
    dir.check_bytes();
}

#[test]
fn a_new_pairing_cannot_replay_an_earlier_queue() {
    let dir = Location::new();
    let mut store =
        SqliteHistory::create(&dir.0, EncryptedRecords::new(&secret()).unwrap()).unwrap();
    let first = secret();
    let replacement = secret();
    assert!(store.enqueue(SENT, MARKER, &first).unwrap());
    assert!(store.pending(B, &replacement).unwrap().is_empty());
    assert!(store.queued_text(SENT, &replacement).unwrap().is_none());
    assert_eq!(
        store.enqueue(next(1), "invalid", &[0; 32]),
        Err(Error::InvalidEntry)
    );
    assert!(store.enqueue(next(1), "different", &replacement).unwrap());
    assert!(store.pending(B, &first).unwrap().is_empty());
    assert_eq!(store.pending(B, &replacement).unwrap(), [next(1)]);
    assert!(
        store
            .find(Key::Outgoing(SENT))
            .unwrap()
            .unwrap()
            .confirmation
            .is_none()
    );
    assert_eq!(store.page(B, None).unwrap().entries.len(), 2);
}

#[test]
fn damage_blocks_both_sending_and_confirming_without_partial_commits() {
    let dir = Location::new();
    let route = secret();
    let mut store =
        SqliteHistory::create(&dir.0, EncryptedRecords::new(&secret()).unwrap()).unwrap();
    let db = dir.raw();
    assert!(store.enqueue(SENT, MARKER, &route).unwrap());
    store.save_draft(B, "new words").unwrap();
    let sealed = db
        .query_one("SELECT sealed FROM outboxes", [], |r| {
            r.get::<_, Vec<u8>>(0)
        })
        .unwrap();
    let mac: Vec<u8> = db
        .query_one("SELECT mac FROM outbox_tags", [], |row| row.get(0))
        .unwrap();
    let mut altered = sealed.clone();
    altered[38] ^= 1;
    db.execute("UPDATE outboxes SET sealed=?1", [altered])
        .unwrap();
    assert_eq!(store.pending(B, &route), Err(Error::DamagedRecord));
    assert!(matches!(
        store.queued_text(SENT, &route),
        Err(Error::DamagedRecord)
    ));
    assert_eq!(
        store.enqueue(next(2), "new words", &route),
        Err(Error::DamagedRecord)
    );
    assert_eq!(store.save_confirmation(SENT), Err(Error::DamagedRecord));
    assert!(
        store
            .find(Key::Outgoing(SENT))
            .unwrap()
            .unwrap()
            .confirmation
            .is_none()
    );
    assert!(store.find(Key::Outgoing(next(2))).unwrap().is_none());
    assert_eq!(store.draft(B).unwrap().as_deref(), Some("new words"));
    db.execute("UPDATE outboxes SET sealed=?1", [&sealed])
        .unwrap();
    store.save_confirmation(SENT).unwrap();
    // Restoring both parts together passes authentication. The receipt in
    // the message itself must still prevent a second transmission.
    db.execute("UPDATE outboxes SET sealed=?1", [sealed])
        .unwrap();
    db.execute("UPDATE outbox_tags SET mac=?1", [mac]).unwrap();
    assert_eq!(store.pending(B, &route).unwrap(), [SENT]);
    assert!(matches!(
        store.queued_text(SENT, &route),
        Err(Error::DamagedRecord)
    ));
    assert!(
        store
            .find(Key::Outgoing(SENT))
            .unwrap()
            .unwrap()
            .confirmation
            .is_some()
    );
}

#[test]
fn absent_or_moved_records_never_authorize_a_transmission() {
    for delete in ["DELETE FROM messages", "DELETE FROM message_keys"] {
        let dir = Location::new();
        let route = secret();
        let mut store =
            SqliteHistory::create(&dir.0, EncryptedRecords::new(&secret()).unwrap()).unwrap();
        store.enqueue(SENT, MARKER, &route).unwrap();
        let db = dir.raw();
        db.execute(delete, []).unwrap();
        assert!(matches!(
            store.queued_text(SENT, &route),
            Err(Error::DamagedRecord)
        ));
        assert_eq!(store.save_confirmation(SENT), Err(Error::DamagedRecord));
    }
    let dir = Location::new();
    let route = secret();
    let mut store =
        SqliteHistory::create(&dir.0, EncryptedRecords::new(&secret()).unwrap()).unwrap();
    for peer in [A, B] {
        store
            .enqueue(
                MessageKey {
                    recipient: peer,
                    ..SENT
                },
                MARKER,
                &route,
            )
            .unwrap();
    }
    let db = dir.raw();
    let bytes = db
        .query_one(
            "SELECT sealed FROM outboxes WHERE peer=(SELECT peer FROM messages WHERE position=1)",
            [],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .unwrap();
    db.execute("UPDATE outboxes SET sealed=?1", [bytes])
        .unwrap();
    assert!(matches!(
        store.queued_text(SENT, &route),
        Err(Error::DamagedRecord)
    ));
}

#[test]
fn full_queue_leaves_the_next_draft_intact_until_a_receipt_frees_space() {
    let dir = Location::new();
    let route = secret();
    let mut store =
        SqliteHistory::create(&dir.0, EncryptedRecords::new(&secret()).unwrap()).unwrap();
    for i in 0..256 {
        assert!(store.enqueue(next(i), MARKER, &route).unwrap());
    }
    store.save_draft(B, "more").unwrap();
    assert_eq!(store.enqueue(SENT, "more", &route), Err(Error::OutboxFull));
    assert_eq!(store.draft(B).unwrap().as_deref(), Some("more"));
    assert!(store.find(Key::Outgoing(SENT)).unwrap().is_none());
    store.save_confirmation(next(133)).unwrap();
    assert!(store.enqueue(SENT, "more", &route).unwrap());
    let keys = store.pending(B, &route).unwrap();
    assert_eq!(keys.len(), 256);
    assert!(!keys.contains(&next(133)));
    assert_eq!(keys.last(), Some(&SENT));
}

#[test]
fn a_missing_queue_cannot_turn_into_an_empty_queue_after_restart() {
    for damage in [
        "DELETE FROM outboxes",
        "UPDATE outboxes SET peer=zeroblob(32)",
        "DELETE FROM outbox_tags",
        "UPDATE outbox_tags SET peer=zeroblob(32)",
        "UPDATE outbox_tags SET mac=zeroblob(16)",
    ] {
        let dir = Location::new();
        let key = secret();
        let route = secret();
        let records = || EncryptedRecords::new(&key).unwrap();
        let mut store = SqliteHistory::create(&dir.0, records()).unwrap();
        store.enqueue(SENT, MARKER, &route).unwrap();
        store.save_draft(B, "next message").unwrap();
        drop(store);
        assert_eq!(dir.raw().execute(damage, []).unwrap(), 1);
        let mut store = SqliteHistory::open(&dir.0, records()).unwrap();
        assert_eq!(store.pending(B, &route), Err(Error::DamagedRecord));
        assert!(matches!(
            store.queued_text(SENT, &route),
            Err(Error::DamagedRecord)
        ));
        assert_eq!(
            store.enqueue(next(1), "next message", &route),
            Err(Error::DamagedRecord)
        );
        assert_eq!(store.draft(B).unwrap().as_deref(), Some("next message"));
        assert!(store.find(Key::Outgoing(next(1))).unwrap().is_none());
        assert_eq!(store.save_confirmation(SENT), Err(Error::DamagedRecord));
        assert!(
            store
                .find(Key::Outgoing(SENT))
                .unwrap()
                .unwrap()
                .confirmation
                .is_none()
        );
        let other = MessageKey {
            recipient: A,
            ..SENT
        };
        assert!(store.enqueue(other, "unrelated", &route).unwrap());
        assert_eq!(store.pending(A, &route).unwrap(), [other]);
        assert_eq!(store.pending(B, &route), Err(Error::DamagedRecord));
    }
}

#[test]
fn restoring_one_older_row_cannot_hide_a_later_send() {
    let dir = Location::new();
    let route = secret();
    let mut store =
        SqliteHistory::create(&dir.0, EncryptedRecords::new(&secret()).unwrap()).unwrap();
    let db = dir.raw();
    store.enqueue(SENT, MARKER, &route).unwrap();
    let first: Vec<u8> = db
        .query_one("SELECT sealed FROM outboxes", [], |row| row.get(0))
        .unwrap();
    store.enqueue(next(2), "also in the queue", &route).unwrap();
    db.execute("UPDATE outboxes SET sealed=?1", [first])
        .unwrap();
    assert_eq!(store.pending(B, &route), Err(Error::DamagedRecord));
    assert_eq!(store.save_confirmation(SENT), Err(Error::DamagedRecord));
}

#[test]
fn failure_writing_the_tag_rolls_back_the_draft_message_and_queue() {
    let dir = Location::new();
    let route = secret();
    let mut store =
        SqliteHistory::create(&dir.0, EncryptedRecords::new(&secret()).unwrap()).unwrap();
    let other = MessageKey {
        recipient: A,
        ..SENT
    };
    store.enqueue(other, "unrelated", &route).unwrap();
    store.save_draft(B, MARKER).unwrap();

    // Force only the second table write to fail.
    let db = dir.raw();
    db.execute_batch("CREATE UNIQUE INDEX one_tag ON outbox_tags((1));")
        .unwrap();
    assert!(matches!(
        store.enqueue(SENT, MARKER, &route),
        Err(Error::Database(_))
    ));
    assert!(store.pending(B, &route).unwrap().is_empty());
    assert!(store.find(Key::Outgoing(SENT)).unwrap().is_none());
    assert_eq!(store.draft(B).unwrap().as_deref(), Some(MARKER));
    assert_eq!(store.pending(A, &route).unwrap(), [other]);
    db.execute_batch("DROP INDEX one_tag;").unwrap();
    assert!(store.enqueue(SENT, MARKER, &route).unwrap());
    assert_eq!(store.pending(B, &route).unwrap(), [SENT]);
}

#[test]
fn first_enqueue_upgrades_older_stores_only_if_it_commits() {
    for old in [3_i64, 4, 5] {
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
        if old == 3 {
            db.execute_batch("DROP TABLE drafts; PRAGMA user_version=3;")
                .unwrap();
        }
        if old == 5 {
            store
                .insert_file(Key::Incoming(RECEIVED), FileName::new("x").unwrap(), 0)
                .unwrap();
        }
        assert!(store.pending(B, &route).unwrap().is_empty());
        assert_eq!(version(), old);
        assert_eq!(store.enqueue(SENT, " ", &route), Err(Error::InvalidText));
        assert_eq!(
            store.enqueue(SENT, MARKER, &[0; 32]),
            Err(Error::InvalidEntry)
        );
        assert_eq!(version(), old);
        assert!(store.find(Key::Outgoing(SENT)).unwrap().is_none());
        assert!(store.enqueue(SENT, MARKER, &route).unwrap());
        assert_eq!(version(), 6);
        drop(store);
        let mut store = SqliteHistory::open(&dir.0, records()).unwrap();
        assert_eq!(store.pending(B, &route).unwrap(), [SENT]);
        store.save_draft(B, "another").unwrap();
        assert!(store.queued_text(SENT, &route).unwrap().is_some());
        if old == 5 {
            assert!(store.find(Key::Incoming(RECEIVED)).unwrap().is_some());
        }
        drop(store);
        db.pragma_update(None, "user_version", 5).unwrap();
        assert!(matches!(
            SqliteHistory::open(&dir.0, records()),
            Err(Error::InvalidStore)
        ));
        db.execute_batch("PRAGMA user_version=6; DROP TABLE outboxes;")
            .unwrap();
        assert!(matches!(
            SqliteHistory::open(&dir.0, records()),
            Err(Error::InvalidStore)
        ));
    }
}

#[test]
fn a_damaged_queue_ends_with_the_friendship_it_belongs_to() {
    let dir = Location::new();
    let (first, second) = (secret(), secret());
    let mut store =
        SqliteHistory::create(&dir.0, EncryptedRecords::new(&secret()).unwrap()).unwrap();
    store.enqueue(SENT, MARKER, &first).unwrap();
    let other = MessageKey {
        recipient: A,
        ..SENT
    };
    store.enqueue(other, "unrelated", &first).unwrap();
    dir.raw()
        .execute("UPDATE outbox_tags SET mac=zeroblob(16)", [])
        .unwrap();
    assert_eq!(store.pending(B, &first), Err(Error::DamagedRecord));
    assert_eq!(store.pending(B, &second), Err(Error::DamagedRecord));
    store.save_draft(B, "unfinished").unwrap();
    store.discard_outbox(B).unwrap();
    assert_eq!(store.draft(B).unwrap().as_deref(), Some("unfinished"));
    let old = store.locate(Key::Outgoing(SENT)).unwrap().unwrap().1;
    assert_eq!(old.text(), Some(MARKER));
    assert!(old.confirmation.is_none());
    assert!(store.pending(B, &second).unwrap().is_empty());
    assert!(store.enqueue(next(1), "again", &second).unwrap());
    assert_eq!(store.pending(B, &second).unwrap(), [next(1)]);
    assert_eq!(store.pending(A, &first), Err(Error::DamagedRecord));
}

#[test]
fn failing_to_retire_a_queue_preserves_both_pieces() {
    let dir = Location::new();
    let route = secret();
    let mut store =
        SqliteHistory::create(&dir.0, EncryptedRecords::new(&secret()).unwrap()).unwrap();
    store.discard_outbox(B).unwrap();
    store.enqueue(SENT, MARKER, &route).unwrap();
    let db = dir.raw();
    db.execute("ALTER TABLE outbox_tags RENAME TO inaccessible", [])
        .unwrap();
    assert!(matches!(store.discard_outbox(B), Err(Error::Database(_))));
    db.execute("ALTER TABLE inaccessible RENAME TO outbox_tags", [])
        .unwrap();
    assert_eq!(store.pending(B, &route).unwrap(), [SENT]);
    assert!(store.queued_text(SENT, &route).unwrap().is_some());
}
