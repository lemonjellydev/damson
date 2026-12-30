use super::{A, B, ID, Location, MARKER, RECEIVED, SENT, readable};
use damson_core::history::{Content, Entry, History, Key};
use damson_core::sqlite::{
    EncryptedRecords, Error, ProtectionError::InvalidRecord, RecordProtection, SqliteHistory,
};
use damson_core::{Delivery, IncomingKey, MAX_TEXT_BYTES, MessageKey, PeerId, receive};

pub(super) fn secret() -> [u8; 32] {
    let mut bytes = [0; 32];
    aws_lc_rs::rand::fill(&mut bytes).unwrap();
    bytes
}

fn outgoing() -> Entry {
    Entry {
        key: Key::Outgoing(SENT),
        content: Content::Text(MARKER.to_owned()),
        answers: None,
        confirmation: None,
    }
}

#[test]
fn lookup_tags_are_stable_and_scoped_to_the_profile_direction_and_ids() {
    let first = secret();
    let tags = |secret| {
        let p = EncryptedRecords::new(secret).unwrap();
        [
            p.profile_tag().unwrap(),
            p.peer_tag(B).unwrap(),
            p.peer_tag(A).unwrap(),
            p.key_tag(Key::Incoming(RECEIVED)).unwrap(),
            p.key_tag(Key::Outgoing(SENT)).unwrap(),
            p.key_tag(Key::Outgoing(MessageKey {
                recipient: A,
                ..SENT
            }))
            .unwrap(),
            p.key_tag(Key::Outgoing(MessageKey {
                message: ID - 1,
                ..SENT
            }))
            .unwrap(),
        ]
    };
    let original = tags(&first);
    assert!(tags(&first) == original);
    let other = tags(&secret());
    for (i, tag) in original.iter().enumerate() {
        assert!(!original[..i].contains(tag));
        assert!(!other.contains(tag));
    }
}

#[test]
fn every_seal_uses_a_fresh_nonce_even_at_the_same_position() {
    let records = EncryptedRecords::new(&secret()).unwrap();
    let mut entry = outgoing();
    let first = records.seal(1, &entry).unwrap();
    let second = records.seal(1, &entry).unwrap();
    entry.confirmation = Some(SENT);
    let confirmed = records.seal(1, &entry).unwrap();
    let nonces = [&first[1..13], &second[1..13], &confirmed[1..13]];
    assert!(nonces[0] != nonces[1] && nonces[0] != nonces[2] && nonces[1] != nonces[2]);
    assert!(records.open(1, &first).unwrap() == outgoing());
    assert!(records.open(1, &confirmed).unwrap() == entry);
}

#[test]
fn altered_truncated_or_misplaced_records_are_rejected() {
    let records = EncryptedRecords::new(&secret()).unwrap();
    let other = EncryptedRecords::new(&secret()).unwrap();
    let mut sealed = records.seal(7, &outgoing()).unwrap();
    assert!(matches!(other.open(7, &sealed), Err(InvalidRecord)));
    for position in [-1, 0, 6, 8, i64::MAX] {
        assert!(matches!(
            records.open(position, &sealed),
            Err(InvalidRecord)
        ));
    }
    for i in 0..sealed.len() {
        assert!(matches!(records.open(7, &sealed[..i]), Err(InvalidRecord)));
        sealed[i] ^= 1;
        assert!(matches!(records.open(7, &sealed), Err(InvalidRecord)));
        sealed[i] ^= 1;
    }
    sealed.push(0);
    assert!(matches!(records.open(7, &sealed), Err(InvalidRecord)));
}

#[test]
fn inconsistent_entries_cannot_be_sealed_as_delivered() {
    let records = EncryptedRecords::new(&secret()).unwrap();
    let mut entry = outgoing();
    for receipt in [
        MessageKey {
            recipient: A,
            ..SENT
        },
        MessageKey { message: 0, ..SENT },
    ] {
        entry.confirmation = Some(receipt);
        assert!(matches!(records.seal(1, &entry), Err(InvalidRecord)));
    }
    entry.key = Key::Incoming(RECEIVED);
    entry.confirmation = Some(SENT);
    assert!(matches!(records.seal(1, &entry), Err(InvalidRecord)));
}

#[test]
fn preserves_exact_text_and_full_width_identifiers_at_the_limits() {
    let records = EncryptedRecords::new(&secret()).unwrap();
    let mut entry = Entry {
        key: Key::Incoming(IncomingKey {
            sender: PeerId(u128::MAX),
            message: 0,
        }),
        content: Content::Text(" \0\u{1f3ae}\n".to_owned()),
        answers: None,
        confirmation: None,
    };
    let Content::Text(text) = &mut entry.content else {
        unreachable!()
    };
    text.push_str(&" ".repeat(MAX_TEXT_BYTES - text.len()));
    let sealed = records.seal(i64::MAX, &entry).unwrap();
    assert!(records.open(i64::MAX, &sealed).unwrap() == entry);
    assert!(matches!(records.seal(0, &entry), Err(InvalidRecord)));
    let Content::Text(text) = &mut entry.content else {
        unreachable!()
    };
    text.push('x');
    assert!(matches!(records.seal(1, &entry), Err(InvalidRecord)));
    entry.content = Content::Text("\n  ".to_owned());
    assert!(matches!(records.seal(1, &entry), Err(InvalidRecord)));
}

#[test]
fn encrypted_history_reopens_offline_with_only_saved_confirmations() {
    let dir = Location::new();
    let key = secret();
    let protection = || EncryptedRecords::new(&key).unwrap();
    let mut store = SqliteHistory::create(&dir.0, protection()).unwrap();
    let second = MessageKey { message: 0, ..SENT };
    assert!(store.insert_outgoing(SENT, MARKER).unwrap());
    assert!(
        receive(B, ID, MARKER, |k, t| store.insert_incoming(k, t))
            .unwrap()
            .is_new
    );
    store.save_confirmation(SENT).unwrap();
    assert!(store.insert_outgoing(second, "pending").unwrap());
    dir.check_bytes();
    drop(store);
    dir.check_bytes();
    assert!(matches!(
        SqliteHistory::open(&dir.0, EncryptedRecords::new(&secret()).unwrap()),
        Err(Error::WrongProfile)
    ));

    let mut store = SqliteHistory::open(&dir.0, protection()).unwrap();
    assert!(
        !receive(B, ID, MARKER, |k, t| store.insert_incoming(k, t))
            .unwrap()
            .is_new
    );
    let page = readable(store.page(B, None).unwrap());
    assert_eq!(page.len(), 3);
    assert!(page[0].key == Key::Outgoing(SENT) && page[0].text() == Some(MARKER));
    assert_eq!(
        page[0].restore_outgoing().unwrap().unwrap().status(),
        Delivery::Delivered
    );
    assert!(page[1].key == Key::Incoming(RECEIVED) && page[1].text() == Some(MARKER));
    assert!(page[2].key == Key::Outgoing(second));
    assert_eq!(
        page[2].restore_outgoing().unwrap().unwrap().status(),
        Delivery::Unconfirmed
    );
    assert!(store.page(A, None).unwrap().entries.is_empty());
}

#[test]
fn a_damaged_row_cannot_authorize_a_receipt_or_hide_a_later_message() {
    let dir = Location::new();
    let mut store =
        SqliteHistory::create(&dir.0, EncryptedRecords::new(&secret()).unwrap()).unwrap();
    store.insert_incoming(RECEIVED, MARKER).unwrap();
    store.insert_outgoing(SENT, "reply").unwrap();
    dir.raw().execute(
        "UPDATE messages SET sealed=(SELECT sealed FROM messages WHERE position=2) WHERE position=1",
        [],
    ).unwrap();
    assert!(matches!(
        receive(B, ID, MARKER, |k, t| store.insert_incoming(k, t)),
        Err(damson_core::MessageError::Storage(Error::DamagedRecord))
    ));
    let page = store.page(B, None).unwrap();
    assert_eq!(page.entries.len(), 2);
    assert!(page.entries[0].is_err());
    assert_eq!(page.entries[1].as_ref().unwrap().text().unwrap(), "reply");
}

#[test]
fn damaged_lookup_blocks_repeats_and_reconciliation_across_reopen() {
    let dir = Location::new();
    let secret = secret();
    let protection = || EncryptedRecords::new(&secret).unwrap();
    let mut store = SqliteHistory::create(&dir.0, protection()).unwrap();
    store.insert_incoming(RECEIVED, MARKER).unwrap();
    assert!(store.insert_outgoing(SENT, "reply").unwrap());
    dir.raw()
        .execute(
            "UPDATE messages SET lookup=CASE position WHEN 1 THEN zeroblob(32) ELSE ?1 END",
            [[1u8; 32]],
        )
        .unwrap();

    let check = |store: &mut SqliteHistory<EncryptedRecords>| {
        for key in [Key::Incoming(RECEIVED), Key::Outgoing(SENT)] {
            assert!(matches!(store.find(key), Err(Error::DamagedRecord)));
        }
        for text in [MARKER, "different"] {
            assert!(matches!(
                receive(B, ID, text, |k, t| store.insert_incoming(k, t)),
                Err(damson_core::MessageError::Storage(Error::DamagedRecord))
            ));
        }
        assert!(matches!(
            damson_core::reconcile_insert(SENT, "reply", |key| {
                store
                    .find(Key::Outgoing(key))
                    .map(|row| row.map(|e| e.text().unwrap().to_owned()))
            }),
            Err(damson_core::MessageError::Storage(Error::DamagedRecord))
        ));
        assert_eq!(
            store.insert_outgoing(SENT, "reply"),
            Err(Error::DamagedRecord)
        );
        assert_eq!(store.save_confirmation(SENT), Err(Error::DamagedRecord));
        let page = store.page(B, None).unwrap();
        assert_eq!(page.entries.len(), 2);
        assert!(page.entries.iter().all(Result::is_err));
    };
    check(&mut store);
    drop(store);
    check(&mut SqliteHistory::open(&dir.0, protection()).unwrap());
}

#[test]
fn missing_message_does_not_free_its_key_or_position() {
    let dir = Location::new();
    let mut store =
        SqliteHistory::create(&dir.0, EncryptedRecords::new(&secret()).unwrap()).unwrap();
    store.insert_incoming(RECEIVED, MARKER).unwrap();
    dir.raw().execute("DELETE FROM messages", []).unwrap();
    let page = store.ordered_page(B, None).unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].0, 1);
    assert!(page.rows[0].1.is_err());
    assert!(matches!(
        store.find(Key::Incoming(RECEIVED)),
        Err(Error::DamagedRecord)
    ));
    assert_eq!(
        store.insert_incoming(RECEIVED, "changed"),
        Err(Error::DamagedRecord)
    );
    assert!(store.insert_outgoing(SENT, "reply").unwrap());
    let position: i64 = dir
        .raw()
        .query_one("SELECT position FROM messages", [], |row| row.get(0))
        .unwrap();
    assert_eq!(position, 2);
}

#[test]
fn drafts_reopen_by_peer_without_becoming_messages() {
    let dir = Location::new();
    let key = secret();
    let records = || EncryptedRecords::new(&key).unwrap();
    let mut store = SqliteHistory::create(&dir.0, records()).unwrap();
    let full = "a".repeat(MAX_TEXT_BYTES);
    store.save_draft(A, &full).unwrap();
    assert!(matches!(
        store.save_draft(A, &(full.clone() + "b")),
        Err(Error::InvalidText)
    ));
    store.save_draft(B, MARKER).unwrap();
    assert!(readable(store.page(B, None).unwrap()).is_empty());
    dir.check_bytes();
    drop(store);
    dir.check_bytes();
    let mut store = SqliteHistory::open(&dir.0, records()).unwrap();
    assert_eq!(store.draft(B).unwrap().as_deref(), Some(MARKER));
    store.insert_incoming(RECEIVED, "received").unwrap();
    assert_eq!(store.draft(B).unwrap().as_deref(), Some(MARKER));
    assert!(store.insert_outgoing(SENT, "sent").unwrap());
    assert_eq!(store.draft(B).unwrap(), None);
    let next = "  later\n\n";
    store.save_draft(B, next).unwrap();
    assert!(!store.insert_outgoing(SENT, "sent").unwrap());
    store.save_confirmation(SENT).unwrap();
    assert_eq!(store.draft(B).unwrap().as_deref(), Some(next));
    store.save_draft(B, "").unwrap();
    drop(store);
    let store = SqliteHistory::open(&dir.0, records()).unwrap();
    assert_eq!(store.draft(B).unwrap(), None);
    assert_eq!(store.draft(A).unwrap(), Some(full));
}

#[test]
fn drafts_reject_misplaced_or_incomplete_records() {
    let dir = Location::new();
    let key = secret();
    let records = EncryptedRecords::new(&key).unwrap();
    let tag = records.peer_tag(A).unwrap();
    let mut store = SqliteHistory::create(&dir.0, records).unwrap();
    store.save_draft(B, MARKER).unwrap();
    let db = dir.raw();
    let read = || {
        db.query_one("SELECT sealed FROM drafts", [], |row| {
            row.get::<_, Vec<u8>>(0)
        })
        .unwrap()
    };
    let first = read();
    store.save_draft(B, MARKER).unwrap();
    assert_ne!(first, read());
    db.execute("UPDATE drafts SET peer=?1", [tag]).unwrap();
    assert!(matches!(store.draft(A), Err(Error::DamagedRecord)));
    store.save_draft(A, MARKER).unwrap();
    db.execute("UPDATE drafts SET sealed=substr(sealed,1,1)", [])
        .unwrap();
    assert!(matches!(store.draft(A), Err(Error::DamagedRecord)));
}

#[test]
fn a_failed_draft_delete_rolls_back_the_send() {
    let dir = Location::new();
    let key = secret();
    let records = || EncryptedRecords::new(&key).unwrap();
    let mut store = SqliteHistory::create(&dir.0, records()).unwrap();
    store.save_draft(B, MARKER).unwrap();
    let db = dir.raw();
    db.execute("ALTER TABLE drafts RENAME TO inaccessible", [])
        .unwrap();
    assert!(store.insert_outgoing(SENT, MARKER).is_err());
    db.execute("ALTER TABLE inaccessible RENAME TO drafts", [])
        .unwrap();
    drop(store);
    let mut store = SqliteHistory::open(&dir.0, records()).unwrap();
    assert_eq!(store.draft(B).unwrap().as_deref(), Some(MARKER));
    assert!(store.find(Key::Outgoing(SENT)).unwrap().is_none());
    assert!(store.insert_outgoing(SENT, MARKER).unwrap());
    assert_eq!(store.draft(B).unwrap(), None);
}

#[test]
fn old_history_adds_drafts_only_on_the_first_nonempty_write() {
    let dir = Location::new();
    let key = secret();
    let records = || EncryptedRecords::new(&key).unwrap();
    let mut store = SqliteHistory::create(&dir.0, records()).unwrap();
    store.insert_incoming(RECEIVED, MARKER).unwrap();
    drop(store);
    let db = dir.raw();
    db.execute_batch("DROP TABLE drafts; PRAGMA user_version=3;")
        .unwrap();
    let version = || {
        db.query_one("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    assert!(matches!(
        SqliteHistory::open(&dir.0, EncryptedRecords::new(&secret()).unwrap()),
        Err(Error::WrongProfile)
    ));
    let mut store = SqliteHistory::open(&dir.0, records()).unwrap();
    assert_eq!(store.draft(B).unwrap(), None);
    store.save_draft(B, "").unwrap();
    assert_eq!(version(), 3);
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(store.save_draft(B, "first").unwrap_err().busy());
    assert_eq!(version(), 3);
    assert_eq!(store.draft(B).unwrap(), None);
    assert_eq!(
        store
            .find(Key::Incoming(RECEIVED))
            .unwrap()
            .unwrap()
            .text()
            .unwrap(),
        MARKER
    );
    db.execute_batch("ROLLBACK").unwrap();
    store.save_draft(B, "first").unwrap();
    assert_eq!(version(), 4);
    drop(store);
    let mut store = SqliteHistory::open(&dir.0, records()).unwrap();
    assert_eq!(store.draft(B).unwrap().as_deref(), Some("first"));
    assert_eq!(
        store
            .find(Key::Incoming(RECEIVED))
            .unwrap()
            .unwrap()
            .text()
            .unwrap(),
        MARKER
    );
    db.pragma_update(None, "user_version", 3).unwrap();
    assert!(matches!(store.draft(B), Err(Error::InvalidStore)));
    assert!(store.insert_outgoing(SENT, "later").is_err());
}
