use super::encrypted::secret;
use super::{A, B, Location, MARKER, RECEIVED, SENT};
use damson_core::file::FileName;
use damson_core::history::{History, Key};
use damson_core::social::Smileys;
use damson_core::sqlite::{EncryptedRecords, Error, Reactions, SqliteHistory};
use damson_core::{IncomingKey, MessageKey};
use rusqlite::Connection;

type Store = SqliteHistory<EncryptedRecords>;

const OURS: Key = Key::Outgoing(SENT);
const THEIRS: Key = Key::Incoming(RECEIVED);

fn sent(message: u128) -> MessageKey {
    MessageKey { message, ..SENT }
}

fn received(message: u128) -> IncomingKey {
    IncomingKey {
        message,
        ..RECEIVED
    }
}

fn version(db: &Connection) -> i64 {
    db.query_one("PRAGMA user_version", [], |row| row.get(0))
        .unwrap()
}

/// Position 1 is ours, 2 is theirs, 3 is a file from them.
fn conversation(dir: &Location, key: &[u8; 32]) -> Store {
    let mut store = SqliteHistory::create(&dir.0, EncryptedRecords::new(key).unwrap()).unwrap();
    store.insert_outgoing(SENT, MARKER).unwrap();
    store.save_confirmation(SENT).unwrap();
    store.insert_incoming(RECEIVED, MARKER).unwrap();
    let file = Key::Incoming(received(3));
    let name = FileName::new("x.txt").unwrap();
    assert!(store.insert_file(file, name, 3).unwrap());
    store
}

#[test]
fn a_reply_keeps_its_reference_through_every_state() {
    let dir = Location::new();
    let (key, route) = (secret(), secret());
    let mut store = conversation(&dir, &key);
    assert_eq!(version(&dir.raw()), 5);
    // The same key can't be reused with or without a reference.
    assert!(
        store
            .insert_reply(received(4), "Yes", OURS)
            .unwrap()
            .is_none()
    );
    let again = store.insert_reply(received(4), "Yes", THEIRS).unwrap();
    assert_eq!(again.as_deref(), Some("Yes"), "the first one stays");
    let plain = store.insert_incoming(received(4), "Yes").unwrap();
    assert_eq!(plain.as_deref(), Some("Yes"));
    assert_eq!(version(&dir.raw()), 8);
    // A reference to something that isn't here is kept as well.
    let lost = Key::Incoming(received(77));
    assert!(store.enqueue_reply(sent(5), "No", lost, &route).unwrap());
    assert!(!store.enqueue_reply(sent(5), "No", THEIRS, &route).unwrap());
    let queued = store.queued_text(sent(5), &route).unwrap().unwrap();
    assert!(queued.text() == "No" && queued.answers() == Some(lost));
    store.save_confirmation(sent(5)).unwrap();
    drop(store);
    dir.check_bytes();
    let store = SqliteHistory::open(&dir.0, EncryptedRecords::new(&key).unwrap()).unwrap();
    for (key, text, answers, confirmed) in [
        (Key::Incoming(received(4)), "Yes", Some(OURS), false),
        (Key::Outgoing(sent(5)), "No", Some(lost), true),
        (OURS, MARKER, None, true),
    ] {
        let entry = store.find(key).unwrap().unwrap();
        assert!(entry.text() == Some(text) && entry.answers == answers);
        assert_eq!(entry.confirmation.is_some(), confirmed);
    }
}

#[test]
fn a_reply_answers_another_text_of_the_same_conversation() {
    let dir = Location::new();
    let mut store = conversation(&dir, &secret());
    let own = Key::Incoming(received(4));
    let other = Key::Incoming(IncomingKey {
        sender: A,
        message: 1,
    });
    for answers in [own, other] {
        let refused = store.insert_reply(received(4), "Yes", answers);
        assert_eq!(refused, Err(Error::InvalidEntry));
    }
    assert!(store.find(own).unwrap().is_none());
    assert_eq!(version(&dir.raw()), 5, "nothing was changed");
    // The longest text still fits together with its reference.
    let long = "x".repeat(damson_core::MAX_TEXT_BYTES);
    store.insert_reply(received(4), &long, THEIRS).unwrap();
    assert!(store.find(own).unwrap().unwrap().text() == Some(&long));
}

#[test]
fn a_reaction_waits_until_exactly_that_one_is_confirmed() {
    let dir = Location::new();
    let (key, route) = (secret(), secret());
    let mut store = conversation(&dir, &key);
    let next = |store: &Store| store.pending_reaction(B, &route).unwrap();
    assert!(next(&store).is_none());
    assert!(!store.react(B, 1, Smileys(0), &route).unwrap());
    // Neither files nor other conversations nor missing rows can have any.
    for (peer, position) in [(B, 3), (B, 9), (A, 1)] {
        assert!(!store.react(peer, position, Smileys(1), &route).unwrap());
    }
    assert_eq!(version(&dir.raw()), 5, "nothing was changed");
    assert!(store.react(B, 1, Smileys(1), &route).unwrap());
    assert!(store.react(B, 2, Smileys(4), &route).unwrap());
    assert_eq!(version(&dir.raw()), 8);
    assert!(next(&store) == Some((OURS, Smileys(1))));
    // Changed while the first one is on its way. Its confirmation is too old.
    assert!(store.react(B, 1, Smileys(3), &route).unwrap());
    store.confirm_reaction(OURS, Smileys(1), &route).unwrap();
    assert!(next(&store) == Some((OURS, Smileys(3))));
    drop(store);
    dir.check_bytes();
    let mut store = SqliteHistory::open(&dir.0, EncryptedRecords::new(&key).unwrap()).unwrap();
    assert!(next(&store) == Some((OURS, Smileys(3))));
    store.confirm_reaction(OURS, Smileys(3), &route).unwrap();
    store.confirm_reaction(OURS, Smileys(3), &route).unwrap();
    assert!(next(&store) == Some((THEIRS, Smileys(4))));
    // Taking it back has to reach the friend too.
    assert!(store.react(B, 2, Smileys(0), &route).unwrap());
    assert!(next(&store) == Some((THEIRS, Smileys(0))));
    store.confirm_reaction(THEIRS, Smileys(0), &route).unwrap();
    assert!(next(&store).is_none());
    // A new pairing doesn't send what was meant for the one before it.
    assert!(store.react(B, 2, Smileys(8), &route).unwrap());
    let second = secret();
    assert!(store.pending_reaction(B, &second).unwrap().is_none());
    assert!(store.react(B, 1, Smileys(0), &second).unwrap());
    let waiting = store.pending_reaction(B, &second).unwrap();
    assert!(waiting == Some((OURS, Smileys(0))));
    assert!(store.pending_reaction(B, &[0; 32]).is_err());
}

#[test]
fn a_reaction_never_overtakes_the_text_it_belongs_to() {
    let dir = Location::new();
    let route = secret();
    let mut store = conversation(&dir, &secret());
    assert!(store.enqueue(sent(4), "Look", &route).unwrap());
    assert!(store.react(B, 4, Smileys(1), &route).unwrap());
    assert!(store.pending_reaction(B, &route).unwrap().is_none());
    // Others don't wait for it.
    assert!(store.react(B, 2, Smileys(2), &route).unwrap());
    let next = store.pending_reaction(B, &route).unwrap();
    assert!(next == Some((THEIRS, Smileys(2))));
    store.save_confirmation(sent(4)).unwrap();
    let next = store.pending_reaction(B, &route).unwrap();
    assert!(next == Some((Key::Outgoing(sent(4)), Smileys(1))));
}

#[test]
fn both_people_react_independently() {
    let dir = Location::new();
    let route = secret();
    let mut store = conversation(&dir, &secret());
    let unknown = Key::Outgoing(sent(50));
    let file = Key::Incoming(received(3));
    for key in [unknown, file] {
        assert!(store.save_reaction(key, Smileys(1)).unwrap().is_none());
    }
    assert!(store.save_reaction(OURS, Smileys(0)).unwrap().is_none());
    assert_eq!(version(&dir.raw()), 5, "nothing was changed");
    assert_eq!(store.save_reaction(OURS, Smileys(2)).unwrap(), Some(1));
    assert!(store.save_reaction(OURS, Smileys(2)).unwrap().is_none());
    assert!(store.react(B, 1, Smileys(1), &route).unwrap());
    let both = Reactions {
        mine: Smileys(1),
        theirs: Smileys(2),
    };
    assert_eq!(store.reactions(B, 1).unwrap(), both);
    assert_eq!(store.reactions(B, 2).unwrap(), Reactions::default());
    assert_eq!(store.save_reaction(OURS, Smileys(0)).unwrap(), Some(1));
    assert_eq!(store.reactions(B, 1).unwrap().mine, Smileys(1));
    // Moved to another text, a record is damaged instead of believed.
    dir.raw()
        .execute("UPDATE reactions SET position=2", [])
        .unwrap();
    assert_eq!(store.reactions(B, 2), Err(Error::DamagedRecord));
    // Nothing can be shown there, and the friend must not repeat it forever.
    let damaged = store.text_key(B, 2).unwrap().unwrap();
    assert_eq!(store.save_reaction(damaged, Smileys(4)), Ok(None));
    // The queue skips it.
    assert!(store.react(B, 1, Smileys(1), &route).unwrap());
    assert!(store.pending_reaction(B, &route).unwrap() == Some((OURS, Smileys(1))));
}

#[test]
fn too_many_waiting_reactions_are_refused_and_change_nothing() {
    let dir = Location::new();
    let route = secret();
    let mut store = conversation(&dir, &secret());
    for i in 0..256u32 {
        let key = received(100 + u128::from(i));
        store.insert_incoming(key, MARKER).unwrap();
        assert!(
            store
                .react(B, u64::from(4 + i), Smileys(1), &route)
                .unwrap()
        );
    }
    let full = store.react(B, 1, Smileys(1), &route);
    assert_eq!(full, Err(Error::OutboxFull));
    assert_eq!(store.reactions(B, 1).unwrap(), Reactions::default());
    // One that already waits can still change.
    assert!(store.react(B, 4, Smileys(2), &route).unwrap());
    let first = Key::Incoming(received(100));
    store.confirm_reaction(first, Smileys(2), &route).unwrap();
    assert!(store.react(B, 1, Smileys(1), &route).unwrap());
}

#[test]
fn read_marks_only_move_forward() {
    let dir = Location::new();
    let (key, route) = (secret(), secret());
    let mut store = conversation(&dir, &key);
    store.insert_incoming(received(4), MARKER).unwrap();
    store.insert_outgoing(sent(5), MARKER).unwrap();
    assert!(store.read_mark(B, &route).unwrap().is_none());
    // Own texts, files and other conversations can't be reported.
    for (peer, position) in [(B, 1), (B, 3), (B, 9), (A, 2)] {
        assert!(!store.mark_read(peer, position, &route).unwrap());
    }
    for key in [sent(50), sent(3)] {
        assert!(store.save_read(key, &route).unwrap().is_none());
    }
    assert_eq!(version(&dir.raw()), 5, "nothing was changed");
    assert!(store.mark_read(B, 4, &route).unwrap());
    assert!(!store.mark_read(B, 2, &route).unwrap());
    assert_eq!(store.read_mark(B, &route).unwrap(), Some(4));
    assert_eq!(store.save_read(sent(5), &route).unwrap(), Some(5));
    assert!(store.save_read(SENT, &route).unwrap().is_none());
    drop(store);
    dir.check_bytes();
    let mut store = SqliteHistory::open(&dir.0, EncryptedRecords::new(&key).unwrap()).unwrap();
    assert_eq!(store.read_mark(B, &route).unwrap(), Some(4));
    assert_eq!(store.read_by_friend(B).unwrap(), Some(5));
    assert!(store.read_by_friend(A).unwrap().is_none());
    // A new pairing reports nothing from before. What the friend said stays.
    let second = secret();
    assert!(store.read_mark(B, &second).unwrap().is_none());
    assert!(store.mark_read(B, 2, &second).unwrap());
    assert_eq!(store.read_by_friend(B).unwrap(), Some(5));
}

#[test]
fn a_store_without_its_tables_or_from_later_versions_is_refused() {
    for change in [
        "DROP TABLE reactions",
        "DROP TABLE social",
        "PRAGMA user_version=7",
        "PRAGMA user_version=9",
    ] {
        let dir = Location::new();
        let (key, route) = (secret(), secret());
        let mut store = conversation(&dir, &key);
        assert!(store.react(B, 1, Smileys(1), &route).unwrap());
        drop(store);
        dir.raw().execute_batch(change).unwrap();
        let opened = SqliteHistory::open(&dir.0, EncryptedRecords::new(&key).unwrap());
        let wanted = if change.ends_with('9') {
            Error::NewerSchema
        } else {
            Error::InvalidStore
        };
        assert_eq!(opened.err(), Some(wanted), "{change}");
    }
}
