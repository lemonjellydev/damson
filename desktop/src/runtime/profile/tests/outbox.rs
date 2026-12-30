use super::*;
use crate::link::{Ask, Body, Delivery, Tell, Ticket};
use crate::runtime::{Output, Talk, Worker};
use damson_core::history::{History, Key};
use damson_transport::{Event, Role, Session};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, sync_channel};

mod agenthub;
mod approval;
mod invitations;
mod portraits;
mod recovery;
mod registry;
mod relay;
mod routes;
mod social;

struct Profiles {
    root: PathBuf,
    account: Id,
    dir: PathBuf,
    secret: Secret,
    remote: Identity,
    out: Output,
}
fn until() -> Instant {
    Instant::now() + Duration::from_secs(5)
}
fn send(ticket: u64, text: &str) -> Ask {
    Ask::Send {
        chat: ChatId(0),
        ticket: Ticket(ticket),
        text: text.into(),
        answers: None,
    }
}
impl Profiles {
    fn new() -> (Self, Book, Receiver<Tell>) {
        let (root, account, dir, secret, mut book) = profile_with_friend();
        let signing = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
            .unwrap()
            .to_pkcs8v1()
            .unwrap();
        let remote = Identity::from_pkcs8(signing.as_ref(), "Receiver").unwrap();
        book.friends[0].public = remote.public_key().to_vec();
        let (events, rx) = sync_channel(128);
        let out = Output {
            audio: Default::default(),
            events,
            wake: Box::new(|| {}),
        };
        (
            Self {
                root,
                account,
                dir,
                secret,
                remote,
                out,
            },
            book,
            rx,
        )
    }
    fn open(&self, first: Option<Book>) -> Worker<'_> {
        let create = first.is_some();
        let book =
            first.unwrap_or_else(|| read_book(&self.dir, &self.account, &self.secret).unwrap());
        let profile = Opened::start(
            self.account,
            self.dir.clone(),
            lock(&self.dir).unwrap(),
            self.secret.clone(),
            book,
            create,
        )
        .unwrap();
        let mut worker = Worker::new(profile, &self.root, &self.out);
        worker.online = false;
        worker
    }
    fn connect(&self, worker: &mut Worker<'_>) -> Session {
        let (own, other) = self.sessions(worker, 0, &self.remote);
        worker.talks[0].session = Some(own);
        worker.online = true;

        other
    }
    fn sessions(&self, worker: &Worker<'_>, index: usize, remote: &Identity) -> (Session, Session) {
        let friend = worker.profile.friend(ChatId(index as u64));
        let peer = friend.peer;
        let route = friend.route.clone();
        assert!(worker.talks[index].session.is_none());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client =
            TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_secs(2))
                .unwrap();
        let server = listener.accept().unwrap().0;
        let me = &worker.profile.identity;
        let public = remote.public_key();
        std::thread::scope(|scope| {
            let job = scope.spawn(|| {
                Session::reconnect(client, Role::Client, me, peer, public, &route, until()).unwrap()
            });
            let other = Session::reconnect(
                server,
                Role::Server,
                remote,
                PeerId(7),
                me.public_key(),
                &route,
                until(),
            )
            .unwrap();
            (job.join().unwrap(), other)
        })
    }
}

#[test]
fn relay_cache_stays_private_and_survives_restart() {
    let (pair, book, _events) = Profiles::new();
    let w = pair.open(Some(book));
    assert!(w.profile.relay_list(1024).unwrap().is_none());
    let payload = b"damson-relays-v1 34\n9 west.example.org\n";
    w.profile.store_relay_list(payload).unwrap();
    drop(w);
    let w = pair.open(None);
    let path = pair.dir.join("relay-list");
    let mut stored = fs::read(&path).unwrap();
    assert!(!stored.windows(payload.len()).any(|s| s == payload));
    assert_eq!(&**w.profile.relay_list(1024).unwrap().unwrap(), payload);
    assert!(w.profile.relay_list(payload.len() - 1).is_err());
    stored[0] ^= 1;
    fs::write(&path, stored).unwrap();
    assert!(w.profile.relay_list(1024).is_err());
    drop(w);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn shortcuts_survive_restart_with_and_without_a_status() {
    let (pair, book, events) = Profiles::new();
    let mut w = pair.open(Some(book));
    assert!(w.profile.keys().is_empty());
    let keys = vec![
        KeyEntry {
            action: 2,
            modifiers: 0,
            key: String::new(),
        },
        KeyEntry {
            action: 9,
            modifiers: 3,
            key: "m".into(),
        },
        KeyEntry {
            action: 400,
            modifiers: 0,
            key: "F20".into(),
        },
    ];
    w.command(Ask::SetKeys {
        ticket: Ticket(1),
        value: keys.clone(),
    });
    assert!(events.try_iter().any(|e| matches!(
        e,
        Tell::KeysSaved {
            ticket: Ticket(1),
            result: Ok(())
        }
    )));
    assert_eq!(w.profile.book.encode(false).unwrap()[0], 5);
    drop(w);
    let mut w = pair.open(None);
    assert_eq!(w.profile.keys(), keys);
    assert!(w.profile.status().is_empty());
    w.profile.set_status("Here".into()).unwrap();
    w.profile.manage(ChatId(0), Management::Block).unwrap();
    drop(w);
    let mut w = pair.open(None);
    assert_eq!(w.profile.keys(), keys);
    assert_eq!(w.profile.status(), "Here");
    assert!(!w.profile.friend(ChatId(0)).can_connect());
    w.profile.set_keys(Vec::new()).unwrap();
    assert_eq!(w.profile.book.encode(false).unwrap()[0], 4);
    drop(w);
    let w = pair.open(None);
    assert!(w.profile.keys().is_empty());
    assert_eq!(w.profile.status(), "Here");
    assert!(!w.profile.friend(ChatId(0)).can_connect());
    drop(w);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn shutdown_finishes_an_export_even_while_an_image_is_loading() {
    use crate::link::{FileName, RowId};
    use damson_core::IncomingKey;

    let (pair, book, events) = Profiles::new();
    let mut w = pair.open(Some(book));
    let chat = ChatId(0);
    let id = IncomingKey {
        sender: w.profile.friend(chat).peer,
        message: 9,
    };
    let name = FileName::new("photo.png").unwrap();
    let key = Key::Incoming(id);
    let history = &mut w.profile.history;
    assert!(history.insert_file(key, name.clone(), 7).unwrap());
    let row = RowId(history.locate(key).unwrap().unwrap().0);
    w.profile.pictures.keep_sample(id, row, name.clone());
    history.retain_file(id, &name, 7, 1, 1).unwrap();
    let folder = pair.root.with_file_name(hex(&random::<16>().unwrap()));
    private_directory(&folder, true).unwrap();
    w.command(Ask::Preview { chat, row });
    w.command(Ask::Export {
        chat,
        row,
        folder: folder.clone(),
    });
    w.finish_files();
    let reports: Vec<_> = events.try_iter().collect();
    drop(w);
    let saved = fs::read(folder.join(name.as_str()));
    let files = fs::read_dir(&folder).unwrap().count();
    fs::remove_dir_all(&folder).unwrap();
    fs::remove_dir_all(pair.root).unwrap();
    assert!(
        reports
            .iter()
            .any(|e| matches!(e, Tell::Exported { result: Ok(n), .. } if n == name.as_str()))
    );
    assert!(
        reports
            .iter()
            .any(|e| matches!(e, Tell::Preview { result: Ok(_), .. }))
    );
    assert_eq!(files, 1);
    assert_eq!(saved.unwrap(), b"private");
}

#[test]
fn media_permissions_round_trip_without_changing_shortcuts() {
    let (pair, book, events) = Profiles::new();
    let mut w = pair.open(Some(book));
    assert_eq!(
        w.profile.media_settings(),
        MediaSettings {
            downloads: Downloads::Never,
            autoplay_gifs: true,
            ..MediaSettings::default()
        }
    );
    for downloads in [Downloads::Images, Downloads::All, Downloads::Never] {
        let value = MediaSettings {
            downloads,
            autoplay_gifs: false,
            ..MediaSettings::default()
        };
        w.command(Ask::SetMedia {
            ticket: Ticket(1),
            value,
        });
        assert!(
            events
                .try_iter()
                .any(|e| matches!(e, Tell::MediaSaved { result: Ok(()), .. }))
        );
        drop(w);
        w = pair.open(None);
        assert_eq!(w.profile.media_settings(), value);
        let mut bytes = w.profile.book.encode(false).unwrap();
        assert_eq!(bytes[0], 6);
        for invalid in [3, 0x80] {
            bytes[6] = invalid;
            assert!(matches!(Book::decode(&bytes), Err(IncompleteHistory)));
        }
        let keys = vec![KeyEntry {
            action: 11,
            modifiers: 0,
            key: "F8".into(),
        }];
        w.profile.set_keys(keys.clone()).unwrap();
        drop(w);
        w = pair.open(None);
        assert_eq!(w.profile.keys(), keys);
        assert_eq!(w.profile.media_settings(), value);
    }
    w.profile.set_media(MediaSettings::default()).unwrap();
    assert_eq!(w.profile.book.encode(false).unwrap()[0], 5);
    w.profile.dir = pair.dir.join("absent");
    assert!(
        w.profile
            .set_media(MediaSettings {
                downloads: Downloads::All,
                autoplay_gifs: true,
                ..MediaSettings::default()
            })
            .is_err()
    );
    assert_eq!(w.profile.media_settings().downloads, Downloads::Never);
    drop(w);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn failed_shortcut_updates_do_not_replace_the_saved_preference() {
    let (pair, book, events) = Profiles::new();
    let mut w = pair.open(Some(book));
    let keys = vec![KeyEntry {
        action: 11,
        modifiers: 0,
        key: "F8".into(),
    }];
    w.profile.set_keys(keys.clone()).unwrap();
    let mut invalid = keys.clone();
    invalid[0].action = 0;
    w.command(Ask::SetKeys {
        ticket: Ticket(2),
        value: invalid,
    });
    assert!(events.try_iter().any(|e| matches!(
        e,
        Tell::KeysSaved {
            ticket: Ticket(2),
            result: Err(InvalidKeybindings)
        }
    )));
    w.profile.dir = pair.dir.join("missing");
    w.command(Ask::SetKeys {
        ticket: Ticket(3),
        value: Vec::new(),
    });
    assert!(events.try_iter().any(|e| matches!(
        e,
        Tell::KeysSaved {
            ticket: Ticket(3),
            result: Err(_)
        }
    )));
    assert_eq!(w.profile.keys(), keys);
    w.profile.dir = pair.dir.clone();
    drop(w);
    let w = pair.open(None);
    assert_eq!(w.profile.keys(), keys);
    drop(w);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn setting_a_status_preserves_blocks_and_local_nicknames() {
    let (pair, book, _events) = Profiles::new();
    let mut worker = pair.open(Some(book));
    let chat = ChatId(0);
    worker
        .profile
        .manage(chat, Management::Rename("Alias".into()))
        .unwrap();
    worker.profile.manage(chat, Management::Block).unwrap();
    worker.profile.set_status("Available".into()).unwrap();
    drop(worker);

    let worker = pair.open(None);
    let friend = worker.profile.friend(chat);
    assert_eq!(friend.display(), "Alias");
    assert_eq!(friend.bond, Some(Bond::Blocked));
    assert!(!friend.can_connect());
    assert_eq!(worker.profile.status(), "Available");
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn invalid_or_incomplete_status_fields_prevent_profile_loading() {
    let (pair, mut book, _events) = Profiles::new();
    book.status = "Available".into();
    let mut bytes = book.encode(false).unwrap();
    assert_eq!(bytes[0], 4);
    let start = 6;
    assert_eq!(
        &bytes[start..start + book.status.len()],
        book.status.as_bytes()
    );
    for end in 4..=start + book.status.len() {
        assert!(matches!(
            Book::decode(&bytes[..end]),
            Err(IncompleteHistory)
        ));
    }
    for invalid in [b'\n', 0xff] {
        bytes[start] = invalid;
        assert!(matches!(Book::decode(&bytes), Err(IncompleteHistory)));
    }
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn own_status_survives_restart_and_is_sent_only_to_connected_friends() {
    let (pair, book, events) = Profiles::new();
    let mut worker = pair.open(Some(book));
    let value = "Available this afternoon";
    worker.command(Ask::SetStatus {
        ticket: Ticket(1),
        value: value.into(),
    });
    assert!(events.try_iter().any(
        |e| matches!(e, Tell::StatusSaved { ticket: Ticket(1), result: Ok(v) } if v == value)
    ));
    let stored = fs::read(pair.dir.join("profile")).unwrap();
    assert!(
        !stored
            .windows(value.len())
            .any(|part| part == value.as_bytes())
    );
    drop(worker);

    let mut worker = pair.open(None);
    assert_eq!(worker.profile.status(), value);
    let mut peer = pair.connect(&mut worker);
    worker.poll();
    assert_eq!(
        peer.next_event(until(), &mut worker.profile.history),
        Ok(Event::Status)
    );
    assert_eq!(peer.peer_status(), value);
    let contact = worker.profile.friend(ChatId(0)).peer;
    assert!(
        worker
            .profile
            .history
            .page(contact, None)
            .unwrap()
            .entries
            .is_empty()
    );
    worker.command(Ask::SetStatus {
        ticket: Ticket(2),
        value: String::new(),
    });
    assert!(events.try_iter().any(
        |e| matches!(e, Tell::StatusSaved { ticket: Ticket(2), result: Ok(v) } if v.is_empty())
    ));
    let limit = until();
    while !peer.readable_now().unwrap() {
        assert!(Instant::now() < limit);
        worker.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        peer.next_event(limit, &mut worker.profile.history),
        Ok(Event::Status)
    );
    assert!(peer.peer_status().is_empty());
    worker.command(Ask::GoOffline);
    drop(peer);
    drop(worker);
    let mut worker = pair.open(None);
    assert!(worker.profile.status().is_empty());
    let mut peer = pair.connect(&mut worker);
    worker.poll();
    assert!(!peer.readable_now().unwrap());
    assert!(peer.peer_status().is_empty());
    drop(peer);
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn failed_writes_and_invalid_statuses_cannot_replace_the_announced_value() {
    use crate::link::StatusProblem;
    let (pair, book, events) = Profiles::new();
    let mut worker = pair.open(Some(book));
    worker.profile.set_status("Ready".into()).unwrap();
    worker.command(Ask::SetStatus {
        ticket: Ticket(1),
        value: "x".repeat(129),
    });
    assert!(events.try_iter().any(|e| matches!(
        e,
        Tell::StatusSaved {
            ticket: Ticket(1),
            result: Err(StatusProblem::Invalid)
        }
    )));
    worker.profile.dir = pair.dir.join("absent");
    worker.command(Ask::SetStatus {
        ticket: Ticket(2),
        value: "Changed".into(),
    });
    assert!(events.try_iter().any(|e| matches!(
        e,
        Tell::StatusSaved {
            ticket: Ticket(2),
            result: Err(StatusProblem::Storage(_))
        }
    )));
    worker.profile.dir = pair.dir.clone();
    let mut peer = pair.connect(&mut worker);
    worker.poll();
    assert_eq!(
        peer.next_event(until(), &mut worker.profile.history),
        Ok(Event::Status)
    );
    assert_eq!(peer.peer_status(), "Ready");
    drop(peer);
    drop(worker);
    assert_eq!(pair.open(None).profile.status(), "Ready");
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn a_status_is_visible_only_for_the_session_that_announced_it() {
    let (pair, book, rx) = Profiles::new();
    let mut w = pair.open(Some(book));
    let mut peer = pair.connect(&mut w);
    let status = || {
        rx.try_iter()
            .filter_map(|event| match event {
                Tell::Chats(mut list) => Some(list.remove(0).status),
                _ => None,
            })
            .last()
            .unwrap()
    };
    let limit = until();
    assert!(peer.sync_status("At lunch", limit).unwrap());
    while !w.receive(0) {
        assert!(Instant::now() < limit);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(status(), "At lunch");
    let contact = w.profile.friend(ChatId(0)).peer;
    assert!(
        w.profile
            .history
            .page(contact, None)
            .unwrap()
            .entries
            .is_empty()
    );
    assert_eq!(peer.finish().count(), 0);
    w.command(Ask::GoOffline);
    assert_eq!(status(), "");
    let mut again = pair.connect(&mut w);
    w.chats();
    assert_eq!(status(), "");
    assert!(again.sync_status("Back", until()).unwrap());
    let limit = until();
    while !w.receive(0) {
        assert!(Instant::now() < limit);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(status(), "Back");
    assert_eq!(again.finish().count(), 0);
    w.command(Ask::GoOffline);
}

#[test]
fn offline_text_survives_restart_and_a_lost_receipt_without_duplicates() {
    let (pair, book, rx) = Profiles::new();
    let chat = ChatId(0);
    let peer = book.friends[0].peer;
    let route = book.friends[0].route.clone();
    let mut worker = pair.open(Some(book));
    worker.command(send(1, "first"));
    worker.command(send(2, "second"));
    let keys = worker.profile.history.pending(peer, &route).unwrap();
    assert_eq!(keys.len(), 2);
    let count = |state| {
        rx.try_iter().filter(|e| {
                matches!(e, Tell::Row { row, .. } if matches!(row.body, Body::Mine(_, status) if status == state))
            }).count()
    };
    assert_eq!(count(Delivery::Queued), 2);
    worker
        .profile
        .history
        .save_draft(peer, "newer draft")
        .unwrap();
    worker.profile.close().unwrap();
    drop(worker);

    let mut other_store = Store::create(
        &pair.root.join("other"),
        EncryptedRecords::new(&random().unwrap()).unwrap(),
    )
    .unwrap();
    let mut worker = pair.open(None);
    let mut other = pair.connect(&mut worker);
    // A different conversation must never accept this outbox item.
    let item = worker
        .profile
        .history
        .queued_text(keys[0], &route)
        .unwrap()
        .unwrap();
    assert_eq!(
        other.send_queued(item, until()).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    worker.poll();
    assert_eq!(worker.talks[0].sending, Some(keys[0]));
    let first = other.next_event(until(), &mut other_store).unwrap();
    assert!(
        matches!(first, Event::Received { key, is_new: true } if key.message == keys[0].message)
    );
    // Disconnect while the peer's receipt is waiting in the socket.
    worker.command(Ask::GoOffline);
    assert!(worker.talks[0].session.is_none());
    assert_eq!(worker.profile.history.pending(peer, &route).unwrap(), keys);
    assert!(
        worker
            .profile
            .history
            .find(Key::Outgoing(keys[0]))
            .unwrap()
            .unwrap()
            .confirmation
            .is_none()
    );
    assert_eq!(count(Delivery::Delivered), 0);
    drop(other);
    drop(worker);
    let mut worker = pair.open(None);
    let mut other = pair.connect(&mut worker);
    // Keep a second friend's reconnect due throughout the first send.
    let mut second = friend(19);
    second.bond = Some(Bond::Friend);
    worker.profile.book.friends.push(second);
    worker.talks.push(Talk::new());
    let due = worker.talks[1].retry;
    for (i, key) in keys.iter().enumerate() {
        worker.poll();
        assert_eq!(worker.talks[0].sending, Some(*key));
        let event = other.next_event(until(), &mut other_store).unwrap();
        let Event::Received { key: got, is_new } = event else {
            panic!("expected text")
        };
        assert_eq!(got.message, key.message);
        assert_eq!(is_new, i == 1);
        let limit = until();
        if i == 0 {
            // Both the receipt and another queued text are ready. Neither
            // should prevent the worker from visiting the second friend.
            assert!(
                worker.talks[0]
                    .session
                    .as_mut()
                    .unwrap()
                    .wait_readable(limit)
                    .unwrap()
            );
            worker.poll();
            assert!(
                worker.talks[1].retry > due,
                "reconnect starved by queued delivery"
            );
        }
        while worker.talks[0].sending == Some(*key) {
            worker.poll();
            assert!(Instant::now() < limit);
            std::thread::yield_now();
        }
        assert_eq!(
            worker
                .profile
                .history
                .find(Key::Outgoing(*key))
                .unwrap()
                .unwrap()
                .confirmation,
            Some(*key)
        );
    }
    assert_eq!(count(Delivery::Delivered), 2);
    let rows = other_store.page(PeerId(7), None).unwrap().entries;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].as_ref().unwrap().text(), Some("first"));
    assert_eq!(rows[1].as_ref().unwrap().text(), Some("second"));
    drop(other);
    drop(other_store);
    drop(worker);
    let mut worker = pair.open(None);
    assert!(worker.talks[0].queued.is_empty());
    assert_eq!(
        worker.profile.history.draft(peer).unwrap().as_deref(),
        Some("newer draft")
    );
    worker.command(send(3, "stay here"));
    let former = worker.profile.friend(chat).route.clone();
    worker.command(Ask::Manage {
        chat,
        ticket: Ticket(4),
        change: Management::Block,
    });
    assert!(worker.talks[0].queued.is_empty());
    drop(worker);
    let worker = pair.open(None);
    assert!(worker.talks[0].queued.is_empty());
    assert!(worker.profile.friend(chat).bond == Some(Bond::Blocked));
    assert!(
        worker
            .profile
            .history
            .pending(peer, &former)
            .unwrap()
            .is_empty()
    );
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn a_repeatedly_interrupted_send_waits_while_the_connection_stays_usable() {
    let (pair, book, _rx) = Profiles::new();
    let mut worker = pair.open(Some(book));
    worker.command(send(1, "hello"));
    let key = worker.talks[0].queued[0];
    for delay in [0, 5, 10, 20, 40, 80, 80] {
        let other = pair.connect(&mut worker);
        worker.poll();
        assert_eq!(worker.talks[0].sending, Some(key));
        drop(other);
        let before = Instant::now();
        let end = until();
        while worker.talks[0].session.is_some() {
            worker.poll();
            assert!(Instant::now() < end);
            std::thread::yield_now();
        }
        let talk = &mut worker.talks[0];
        let retry = talk.retry_text.as_mut().unwrap();
        let wait = Duration::from_secs(delay);
        assert!(retry.after >= before + wait && retry.after <= Instant::now() + wait);
        assert_eq!(talk.queued.len(), 1);
        retry.after = Instant::now();
    }
    worker.talks[0].retry_text.as_mut().unwrap().after = until();
    let mut other = pair.connect(&mut worker);
    worker.poll();
    assert!(worker.talks[0].sending.is_none());
    let mut store = Store::create(
        &pair.root.join("other"),
        EncryptedRecords::new(&random().unwrap()).unwrap(),
    )
    .unwrap();
    let incoming = other.send("reply".into(), until(), &mut store).unwrap();
    assert!(
        worker.talks[0]
            .session
            .as_mut()
            .unwrap()
            .wait_readable(until())
            .unwrap()
    );
    worker.poll();
    assert!(matches!(other.next_event(until(),&mut store),Ok(Event::Delivered(k)) if k==incoming));
    assert!(worker.talks[0].sending.is_none());
    worker.command(Ask::Reconnect(ChatId(0)));
    worker.poll();
    assert_eq!(worker.talks[0].sending, Some(key));
    assert!(matches!(
        other.next_event(until(), &mut store),
        Ok(Event::Received { is_new: true, .. })
    ));
    let end = until();
    while worker.talks[0].sending.is_some() {
        worker.poll();
        assert!(Instant::now() < end);
    }
    assert!(worker.talks[0].retry_text.is_none() && worker.talks[0].queued.is_empty());
    drop((other, worker, store));
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn a_second_queued_text_cannot_overtake_a_receipt_or_use_an_expired_session() {
    let (pair, book, _rx) = Profiles::new();
    let route = book.friends[0].route.clone();
    let mut worker = pair.open(Some(book));
    worker.command(send(1, "first"));
    worker.command(send(2, "second"));
    let second = worker.talks[0].queued[1];
    let other = pair.connect(&mut worker);
    worker.poll();
    let session = worker.talks[0].session.as_mut().unwrap();
    for (limit, error) in [
        (until(), std::io::ErrorKind::WouldBlock),
        (Instant::now(), std::io::ErrorKind::TimedOut),
    ] {
        let item = worker
            .profile
            .history
            .queued_text(second, &route)
            .unwrap()
            .unwrap();
        assert_eq!(session.send_queued(item, limit).unwrap_err().kind(), error);
    }
    assert!(session.readable_now().is_err());
    drop((other, worker));
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn an_uncertain_contact_change_leaves_the_previous_queue_recoverable() {
    let (pair, book, _rx) = Profiles::new();
    let mut worker = pair.open(Some(book));
    let chat = ChatId(0);
    worker.command(send(1, "keep this"));
    let key = worker.talks[0].queued[0];
    let former = worker.profile.friend(chat).route.clone();
    worker.profile.close().unwrap();

    // A replacement may be visible even when the directory sync failed.
    // If the previous book returns on restart it still owns its queue.
    worker.profile.book.friends[0].route = Zeroizing::new(random().unwrap());
    worker.retire_queue(chat, false);
    worker.reload_queue(0);
    assert!(worker.talks[0].queued.is_empty());
    assert_eq!(
        worker
            .profile
            .history
            .pending(key.recipient, &former)
            .unwrap(),
        [key]
    );
    drop(worker);

    let worker = pair.open(None);
    assert_eq!(worker.talks[0].queued, [key]);
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn a_paused_queue_recovers_without_a_connection() {
    use crate::link::Problem;
    use crate::runtime::Queue;
    let (pair, book, rx) = Profiles::new();
    let mut worker = pair.open(Some(book));
    worker.command(send(1, "first"));
    for online in [false, true] {
        worker.online = online;
        worker.talks[0].retry = until() + Duration::from_secs(60);
        worker.talks[0].queue = Queue::Retry(until(), Problem::StorageBusy);
        assert!(worker.poll() <= Duration::from_secs(1));
        assert!(matches!(worker.talks[0].queue, Queue::Retry(..)));
        worker.talks[0].queue = Queue::Retry(Instant::now(), Problem::StorageBusy);
        rx.try_iter().for_each(drop);
        worker.poll();
        assert!(matches!(worker.talks[0].queue, Queue::Ready));
        assert!(
            rx.try_iter()
                .any(|t| matches!(t, Tell::OutboxPaused { why: None, .. }))
        );
    }
    assert_eq!(worker.talks[0].queued.len(), 1);
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}

fn shown(rx: &Receiver<Tell>) -> Vec<(String, Delivery)> {
    let row = |t| match t {
        Tell::Row { row, .. } => match row.body {
            Body::Mine(text, state) => Some((text, state)),
            _ => None,
        },
        _ => None,
    };
    rx.try_iter().filter_map(row).collect()
}

#[test]
fn dispatch_requires_a_friend_online_and_a_readable_outbox() {
    use crate::link::Problem;
    use crate::runtime::{Check, Queue};
    let (pair, book, rx) = Profiles::new();
    let mut worker = pair.open(Some(book));
    worker.command(send(1, "first"));
    let key = worker.talks[0].queued[0];
    let _other = pair.connect(&mut worker);
    let state = |queue| Queue::Retry(queue, Problem::StorageBusy);
    let block: [fn(&mut Worker); 4] = [
        |w| w.online = false,
        |w| w.profile.book.friends[0].bond = Some(Bond::Removed),
        |w| w.talks[0].queue = Queue::Paused(Problem::DamagedRecord),
        |w| {
            let key = Key::Outgoing(w.talks[0].queued[0]);
            let why = Problem::StorageBusy;
            w.talks[0].checking = Some(Check::new(key, Ticket(2), "x".into(), why));
        },
    ];
    for block in block {
        block(&mut worker);
        assert!(!worker.dispatch(0) && worker.talks[0].sending.is_none());
        worker.online = true;
        worker.profile.book.friends[0].bond = Some(Bond::Friend);
        worker.talks[0].queue = Queue::Ready;
        worker.talks[0].checking = None;
    }
    worker.profile.book.friends[0].bond = Some(Bond::Removed);
    worker.command(send(3, "nobody is there"));
    assert_eq!(worker.talks[0].queued, [key]);
    worker.profile.book.friends[0].bond = Some(Bond::Friend);
    worker.talks[0].queue = state(until());
    assert!(!worker.dispatch(0));
    worker.talks[0].queue = Queue::Ready;
    assert_eq!(shown(&rx), [("first".into(), Delivery::Queued)]);
    assert!(worker.dispatch(0) && worker.talks[0].sending == Some(key));
    assert_eq!(shown(&rx), [("first".into(), Delivery::Sending)]);
    worker.command(send(2, "second"));
    assert_eq!(shown(&rx), [("second".into(), Delivery::Queued)]);
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn a_failed_attempt_ends_the_connection_and_stays_queued() {
    let (pair, book, rx) = Profiles::new();
    let route = book.friends[0].route.clone();
    let mut worker = pair.open(Some(book));
    worker.command(send(1, "first"));
    let key = worker.talks[0].queued[0];
    let _other = pair.connect(&mut worker);
    let item = worker.profile.history.queued_text(key, &route);
    let session = worker.talks[0].session.as_mut().unwrap();
    // This closes the connection, which the worker doesn't know yet.
    let item = item.unwrap().unwrap();
    assert!(session.send_queued(item, Instant::now()).is_err());
    rx.try_iter().for_each(drop);
    worker.dispatch(0);
    let talk = &worker.talks[0];
    assert!(talk.session.is_none() && talk.sending.is_none() && talk.retry_text.is_some());
    assert_eq!(talk.queued, [key]);
    assert!(
        shown(&rx)
            .iter()
            .all(|(_, state)| *state == Delivery::Queued)
    );
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn a_reconciled_save_still_reaches_the_recipient() {
    use crate::link::Problem;
    use crate::runtime::Check;
    let (pair, book, rx) = Profiles::new();
    let (peer, route) = (book.friends[0].peer, book.friends[0].route.clone());
    let mut worker = pair.open(Some(book));
    let key = damson_core::MessageKey {
        recipient: peer,
        message: 5,
    };
    assert!(
        worker
            .profile
            .history
            .enqueue(key, "first", &route)
            .unwrap()
    );
    let (ticket, why) = (Ticket(1), Problem::StorageBusy);
    worker.talks[0].checking = Some(Check::new(Key::Outgoing(key), ticket, "first".into(), why));
    let mut other = pair.connect(&mut worker);
    worker.poll();
    assert!(rx.try_iter().any(|t| matches!(
        t,
        Tell::Saved {
            ticket: Ticket(1),
            ..
        }
    )));
    assert_eq!(worker.talks[0].sending, Some(key));
    let cipher = EncryptedRecords::new(&random().unwrap()).unwrap();
    let mut store = Store::create(&pair.root.join("other"), cipher).unwrap();
    let Event::Received {
        key: got,
        is_new: true,
    } = other.next_event(until(), &mut store).unwrap()
    else {
        panic!("expected a new message")
    };
    assert_eq!(got.message, key.message);
    assert_eq!(
        store.find(Key::Incoming(got)).unwrap().unwrap().text(),
        Some("first")
    );
    let limit = until();
    while worker.talks[0].sending.is_some() {
        worker.poll();
        assert!(Instant::now() < limit);
        std::thread::yield_now();
    }
    assert!(worker.talks[0].queued.is_empty());
    assert!(shown(&rx).contains(&("first".into(), Delivery::Delivered)));
    drop((worker, store));
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn incoming_traffic_cannot_hold_back_a_queued_text() {
    let (pair, book, _rx) = Profiles::new();
    let mut worker = pair.open(Some(book));
    worker.command(send(1, "first"));
    let mut other = pair.connect(&mut worker);
    let cipher = EncryptedRecords::new(&random().unwrap()).unwrap();
    let mut store = Store::create(&pair.root.join("other"), cipher).unwrap();
    other.send("hello".into(), until(), &mut store).unwrap();
    let session = worker.talks[0].session.as_mut().unwrap();
    assert!(session.wait_readable(until()).unwrap());
    let before = worker.talks[0].last;
    worker.poll();
    assert!(worker.talks[0].last > before, "nothing came in");
    assert!(worker.talks[0].sending.is_some());
    drop((worker, store));
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn a_retired_permission_is_noticed_before_sending() {
    let (pair, book, rx) = Profiles::new();
    let peer = book.friends[0].peer;
    let mut worker = pair.open(Some(book));
    worker.command(send(1, "first"));
    let _other = pair.connect(&mut worker);
    worker.profile.history.discard_outbox(peer).unwrap();
    rx.try_iter().for_each(drop);
    assert!(!worker.dispatch(0));
    assert!(worker.talks[0].queued.is_empty() && worker.talks[0].sending.is_none());
    assert_eq!(shown(&rx), [("first".into(), Delivery::Unconfirmed)]);
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn pairing_again_ends_the_earlier_queue_on_disk() {
    use damson_transport::pairing::{Code, Invitation};
    let (pair, book, rx) = Profiles::new();
    let (peer, old) = (book.friends[0].peer, book.friends[0].route.clone());
    let mut worker = pair.open(Some(book));
    worker.command(send(1, "first"));
    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut invitation = Invitation::create(&pair.remote, &socket).unwrap();
    let code = Code::parse(&invitation.code().unwrap()).unwrap();
    let me = worker.profile.identity.clone();
    let job = std::thread::spawn(move || {
        let request = code.send_request(&me, until()).unwrap();
        request.decision(until()).unwrap().unwrap()
    });
    let stream = socket.accept().unwrap().0;
    let id = invitation.receive(stream, until()).unwrap();
    let other = invitation.approve(id, until()).unwrap();
    let contact = job.join().unwrap();
    let job = std::thread::spawn(move || other.start_chat(PeerId(7), until()).unwrap());
    rx.try_iter().for_each(drop);
    assert_eq!(worker.connect(contact), Ok(ChatId(0)));
    let _other = job.join().unwrap();
    assert!(worker.talks[0].queued.is_empty());
    assert_eq!(shown(&rx), [("first".into(), Delivery::Unconfirmed)]);
    // Also the stored one, or a damaged queue would outlive the friendship.
    assert!(
        worker
            .profile
            .history
            .pending(peer, &old)
            .unwrap()
            .is_empty()
    );
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn a_paused_chat_refuses_texts_until_the_queue_can_be_read_again() {
    use crate::link::Problem;
    use crate::runtime::Queue;
    let (pair, book, rx) = Profiles::new();
    let chat = ChatId(0);
    let mut worker = pair.open(Some(book));
    worker.command(send(1, "first"));
    worker.online = true;
    for look in [Ask::Open(chat), Ask::Reconnect(chat)] {
        worker.talks[0].queue = Queue::Paused(Problem::DamagedRecord);
        worker.command(send(2, "second"));
        assert!(rx.try_iter().any(|t| matches!(
            t,
            Tell::Refused {
                ticket: Ticket(2),
                why: Problem::DamagedRecord,
                ..
            }
        )));
        assert_eq!(worker.talks[0].queued.len(), 1);
        worker.command(look);
        assert!(matches!(worker.talks[0].queue, Queue::Ready));
    }
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn only_a_lost_connection_delays_a_text_and_only_that_text() {
    let (pair, book, _rx) = Profiles::new();
    let peer = book.friends[0].peer;
    let mut worker = pair.open(Some(book));
    worker.command(send(1, "first"));
    let _first = pair.connect(&mut worker);
    assert!(worker.dispatch(0));
    worker.command(Ask::GoOffline);
    assert!(worker.talks[0].retry_text.is_none());
    for _ in 0..2 {
        let _other = pair.connect(&mut worker);
        assert!(worker.dispatch(0));
        worker.disconnect(0);
    }
    let _other = pair.connect(&mut worker);
    assert!(!worker.dispatch(0), "the second loss has to wait");
    worker.profile.history.discard_outbox(peer).unwrap();
    worker.command(send(2, "second"));
    assert!(worker.talks[0].retry_text.is_some());
    assert_eq!(
        worker.talks[0].sending,
        worker.talks[0].queued.front().copied()
    );
    assert!(worker.talks[0].sending.is_some());
    worker.disconnect(0);
    // The second text has lost only one attempt. It can retry immediately.
    assert!(worker.talks[0].retry_text.as_ref().unwrap().after <= Instant::now());
    let _reopened = pair.connect(&mut worker);
    assert!(worker.dispatch(0));
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn a_live_call_needs_an_answer_and_hangup_keeps_the_chat() {
    use crate::link::{CallEnd, CallId, CallPhase};
    use crate::runtime::audio::{Callback, Microphone};
    use damson_transport::voice::CallEvent;

    let (pair, book, rx) = Profiles::new();
    let mut worker = pair.open(Some(book));
    let mut other = pair.connect(&mut worker);
    let mut store = Store::create(
        &pair.root.join("peer"),
        EncryptedRecords::new(&random().unwrap()).unwrap(),
    )
    .unwrap();
    let id = other.ring(until()).unwrap();
    let limit = until();
    let receive = |worker: &mut Worker<'_>| {
        while !worker.receive(0) {
            assert!(Instant::now() < limit);
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    receive(&mut worker);
    let call = rx
        .try_iter()
        .find_map(|e| match e {
            Tell::Call(s) if s.phase == CallPhase::Ringing => Some(s.id),
            _ => None,
        })
        .unwrap();
    assert!(matches!(call, CallId::Theirs(_)));
    assert!(Microphone::new(pair.out.audio.clone(), call).is_none());
    worker.command(Ask::AnswerCall(call));
    assert!(Microphone::new(pair.out.audio.clone(), call).is_none());
    assert!(
        matches!(other.next_event(until(),&mut store),Ok(Event::Call(CallEvent::Connected(i))) if i==id)
    );
    // Each end sends a pulse as soon as it is connected.
    receive(&mut worker);
    receive(&mut worker);
    assert!(
        matches!(other.next_event(until(),&mut store),Ok(Event::Call(CallEvent::Pulse(i,_))) if i==id)
    );
    let mut mic = Microphone::new(pair.out.audio.clone(), call).unwrap();
    let samples = [71; damson_core::voice::SAMPLES];
    // The device threads of the call may hold the line for a moment.
    let mut heard = || loop {
        match mic.heard(&samples) {
            Callback::Busy => assert!(Instant::now() < limit),
            result => return result,
        }
    };
    assert_eq!(heard(), Callback::Complete);
    assert!(worker.pump_audio());
    assert!(
        matches!(other.next_event(until(),&mut store),Ok(Event::Call(CallEvent::Playback(i,block))) if i==id && *block==samples)
    );
    // Blocks this quiet are no speech.
    assert!(!rx.try_iter().any(|e| matches!(e, Tell::Speaking { .. })));
    for _ in 0..3 {
        let loud = Box::new([4000; damson_core::voice::SAMPLES]);
        other.voice(id, loud, until()).unwrap();
        receive(&mut worker);
    }
    assert!(worker.pump_audio());
    let speaking = |rx: &std::sync::mpsc::Receiver<Tell>| {
        let mut all = rx.try_iter().filter_map(|e| match e {
            Tell::Speaking { call: i, now } if i == call => Some((now.mine, now.friend)),
            _ => None,
        });
        (all.next(), all.next())
    };
    assert_eq!(speaking(&rx), (Some((false, true)), None));
    std::thread::sleep(Duration::from_millis(400));
    assert!(worker.pump_audio());
    assert_eq!(speaking(&rx), (Some((false, false)), None));
    let end = Ask::EndCall(call);
    pair.out.audio.stop_if_needed(&end);
    assert_eq!(heard(), Callback::Retired);
    worker.command(end);
    assert!(
        rx.try_iter()
            .any(|e| matches!(e,Tell::CallEnded{call:i,why:CallEnd::Mine} if i==call))
    );
    assert!(
        matches!(other.next_event(until(),&mut store),Ok(Event::Call(CallEvent::Ended(i))) if i==id)
    );
    receive(&mut worker);
    worker.command(send(9, "still here"));
    assert!(worker.talks[0].sending.is_some());
    assert_eq!(
        worker.talks[0].sending,
        worker.talks[0].queued.front().copied()
    );
    assert!(!worker.dispatch(0), "the text is already in flight");
    assert!(matches!(
        other.next_event(until(), &mut store),
        Ok(Event::Received { is_new: true, .. })
    ));
    receive(&mut worker);
    assert!(worker.talks[0].queued.is_empty());
    drop((worker, store, other));
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn reconnecting_keeps_the_ring_limit_for_only_that_friend() {
    use crate::link::CallPhase;
    use damson_transport::voice::CallEvent;
    use invitations::wait;

    let (pair, mut book, rx) = Profiles::new();
    let second = super::capacity::identity();
    let mut contact = friend(9);
    contact.bond = Some(Bond::Friend);
    contact.public = second.public_key().to_vec();
    book.friends.push(contact);
    let mut worker = pair.open(Some(book));
    worker.online = true;
    let mut store = Store::create(
        &pair.root.join("peer"),
        EncryptedRecords::new(&random().unwrap()).unwrap(),
    )
    .unwrap();

    let connect = |w: &mut Worker<'_>, index: usize, identity: &Identity| {
        let chat = ChatId(index as u64);
        let friend = w.profile.friend(chat).clone();
        let (ours, other) = pair.sessions(w, index, identity);
        assert!(w.install_retry(chat, friend, ours));
        other
    };
    let mut caller = connect(&mut worker, 0, &pair.remote);
    for attempt in 0..5 {
        if attempt == 2 || attempt == 4 {
            worker.disconnect(0);
            drop(caller);
            caller = connect(&mut worker, 0, &pair.remote);
        }
        let token = caller.ring(until()).unwrap();
        wait(|| worker.receive(0));
        let ring = rx.try_iter().find_map(|e| match e {
            Tell::Call(s) if s.phase == CallPhase::Ringing => Some(s.id),
            _ => None,
        });
        if attempt < 4 {
            worker.command(Ask::EndCall(ring.unwrap()));
        } else {
            assert!(ring.is_none());
            assert!(worker.media.is_none());
        }
        assert!(matches!(
            caller.next_event(until(), &mut store),
            Ok(Event::Call(CallEvent::Ended(id))) if id == token
        ));
        wait(|| worker.receive(0));
    }
    worker.command(send(7, "still connected"));
    assert!(matches!(
        caller.next_event(until(), &mut store),
        Ok(Event::Received { is_new: true, .. })
    ));
    wait(|| worker.receive(0));
    assert!(worker.talks[0].queued.is_empty());

    let mut other = connect(&mut worker, 1, &second);
    other.ring(until()).unwrap();
    wait(|| worker.receive(1));
    assert!(rx.try_iter().any(|e| matches!(e,
        Tell::Call(s) if s.chat == ChatId(1) && s.phase == CallPhase::Ringing
    )));
    drop((caller, other, worker, store));
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn reconnecting_cannot_skip_a_text_wait_or_confirm_an_unread_message() {
    let (pair, book, rx) = Profiles::new();
    let friend = book.friends[0].clone();
    let mut worker = pair.open(Some(book));
    let first = pair.connect(&mut worker);
    // Keep both directions waiting until the test explicitly releases them.
    let later = until();
    worker.talks[0].incoming_text.charge(later, 1);
    worker.talks[0].outgoing_text.charge(later, 1);
    worker.command(send(1, "queued"));
    worker.disconnect(0);
    drop(first);
    let mut other = pair.connect(&mut worker);
    let mut history = Store::create(
        &pair.root.join("peer"),
        EncryptedRecords::new(&random().unwrap()).unwrap(),
    )
    .unwrap();
    let sent = other.send("reply".into(), until(), &mut history).unwrap();
    let session = worker.talks[0].session.as_mut().unwrap();
    assert!(session.wait_readable(until()).unwrap());
    worker.poll();
    assert!(worker.talks[0].sending.is_none());
    assert_eq!(worker.talks[0].queued.len(), 1);
    assert!(!other.readable_now().unwrap());
    assert!(
        !shown(&rx)
            .iter()
            .any(|(_, status)| *status == Delivery::Delivered)
    );
    assert_eq!(
        worker
            .profile
            .history
            .ordered_page(friend.peer, None)
            .unwrap()
            .rows
            .len(),
        1
    );
    worker.talks[0].incoming_text = Default::default();
    invitations::wait(|| worker.receive(0));
    assert!(
        matches!(other.next_event(until(), &mut history), Ok(Event::Delivered(id)) if id == sent)
    );
    assert!(worker.talks[0].sending.is_none());
    worker.talks[0].outgoing_text = Default::default();
    assert!(worker.dispatch(0));
    assert!(matches!(
        other.next_event(until(), &mut history),
        Ok(Event::Received { is_new: true, .. })
    ));
    invitations::wait(|| worker.receive(0));
    assert!(worker.talks[0].queued.is_empty());
    assert!(shown(&rx).contains(&("queued".into(), Delivery::Delivered)));
    drop((other, worker, history));
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn unavailable_preview_and_export_requests_always_get_one_answer() {
    let (pair, book, events) = Profiles::new();
    let mut w = pair.open(Some(book));
    let row = crate::link::RowId(1);
    for chat in [ChatId(0), ChatId(u64::MAX)] {
        w.command(Ask::Preview { chat, row });
        w.command(Ask::Export {
            chat,
            row,
            folder: pair.root.clone(),
        });
        let mut answers = events
            .try_iter()
            .filter(|e| matches!(e, Tell::Preview { .. } | Tell::Exported { .. }));
        assert!(
            matches!(answers.next(), Some(Tell::Preview { chat: who, row: id, result: Err(_) }) if who == chat && id == row)
        );
        assert!(
            matches!(answers.next(), Some(Tell::Exported { chat: who, row: id, result: Err(_) }) if who == chat && id == row)
        );
        assert!(answers.next().is_none());
    }
    drop(w);
    fs::remove_dir_all(pair.root).unwrap();
}
