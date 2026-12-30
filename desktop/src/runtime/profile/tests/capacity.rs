use super::*;
use crate::link::{Answered, Ask, CodeProblem, RequestId, Tell};
use crate::runtime::{Output, Worker, network::Offer};
use damson_core::history::{History, Key};
use damson_transport::pairing::{Code, Invitation};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::mpsc::{Receiver, sync_channel};

pub(super) fn identity() -> Identity {
    let signing = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
        .unwrap()
        .to_pkcs8v1()
        .unwrap();
    Identity::from_pkcs8(signing.as_ref(), "Peer").unwrap()
}

fn with_contacts(
    count: usize,
    retained: Option<Bond>,
    check: impl FnOnce(&mut Worker<'_>, &Receiver<Tell>, Identity),
) {
    let (root, account, dir, key, mut book) = profile_with_friend();
    let known = identity();
    book.friends
        .extend((1..count).map(|i| friend(100 + i as u128)));
    book.friends[1].bond = Some(Bond::Blocked);
    book.friends[2].bond = retained;
    book.friends[2].public = known.public_key().to_vec();
    let peer = book.friends[0].peer;
    let message = damson_core::MessageKey {
        recipient: peer,
        message: 9,
    };
    let open = |book, create| {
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
    let mut profile = open(book, true);
    profile.history.insert_outgoing(message, "earlier").unwrap();
    profile.history.save_draft(peer, "draft").unwrap();
    profile.close().unwrap();
    drop(profile);
    let reopen = || open(read_book(&dir, &account, &key).unwrap(), false);
    let (events, rx) = sync_channel(64);
    let output = Output {
        audio: Default::default(),
        events,
        wake: Box::new(|| {}),
    };
    let mut worker = Worker::new(reopen(), &root, &output);
    assert_eq!(
        rx.try_iter()
            .any(|event| matches!(event, Tell::ContactLimit(Some(MAX_FRIENDS)))),
        count == MAX_FRIENDS
    );
    check(&mut worker, &rx, known);
    let bond = worker.profile.friend(ChatId(2)).bond;
    worker.profile.close().unwrap();
    drop(worker);
    let saved = reopen();
    assert_eq!(saved.friends().len(), MAX_FRIENDS);
    assert_eq!(saved.friend(ChatId(1)).bond, Some(Bond::Blocked));
    assert_eq!(saved.friend(ChatId(2)).bond, bond);
    assert_eq!(saved.friend(ChatId(2)).peer, PeerId(102));
    assert_eq!(saved.friend(ChatId(0)).peer, peer);
    assert_eq!(saved.history.draft(peer).unwrap().as_deref(), Some("draft"));
    assert!(
        saved
            .history
            .locate(Key::Outgoing(message))
            .unwrap()
            .is_some()
    );
    drop(saved);
    fs::remove_dir_all(root).unwrap();
}

pub(super) fn pair(caller: &Identity, inviter: &Identity) -> (Contact, Contact) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut invitation = Invitation::create(inviter, &listener).unwrap();
    let code = Code::parse(&invitation.code().unwrap()).unwrap();
    let until = Instant::now() + Duration::from_secs(8);
    let caller = caller.clone();
    let job = std::thread::spawn(move || {
        code.send_request(&caller, until)
            .unwrap()
            .decision(until)
            .unwrap()
            .unwrap()
    });
    let request = invitation
        .receive(listener.accept().unwrap().0, until)
        .unwrap();
    let other = invitation.approve(request, until).unwrap();
    (job.join().unwrap(), other)
}

#[test]
fn the_last_slot_stays_with_an_interrupted_pairing() {
    with_contacts(MAX_FRIENDS - 1, Some(Bond::Removed), |worker, rx, _| {
        let remote = identity();
        let (contact, other) = pair(&worker.profile.identity, &remote);
        let peer = contact.peer();
        drop(other);
        assert_eq!(worker.connect(contact), Err(CodeProblem::Pending));
        assert!(
            rx.try_iter()
                .any(|event| matches!(event, Tell::ContactLimit(Some(MAX_FRIENDS))))
        );
        let last = ChatId((MAX_FRIENDS - 1) as u64);
        assert_eq!(worker.profile.friend(last).bond, None);
        let (contact, _other) = pair(&worker.profile.identity, &identity());
        assert_eq!(worker.connect(contact), Err(CodeProblem::ContactLimit));
        let (retry, other) = pair(&worker.profile.identity, &remote);
        let job = std::thread::spawn(move || {
            other
                .start_chat(PeerId(1), Instant::now() + Duration::from_secs(8))
                .unwrap()
        });
        assert_eq!(worker.connect(retry), Ok(last));
        let _session = job.join().unwrap();
        assert_eq!(worker.profile.friend(last).peer, peer);
        assert_eq!(worker.profile.friend(last).bond, Some(Bond::Friend));
        assert!(
            !rx.try_iter()
                .any(|event| matches!(event, Tell::ContactLimit(_)))
        );
    });
}

#[test]
fn a_dismissed_pairing_makes_room_without_moving_other_contacts() {
    let (root, account, dir, key, mut book) = profile_with_friend();
    book.friends
        .extend((1..MAX_FRIENDS).map(|i| friend(100 + i as u128)));
    book.friends[1].bond = Some(Bond::Blocked);
    book.friends[3].bond = Some(Bond::Removed);
    let open = |book, create| {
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
    let mut profile = open(book, true);
    // Friends, removed and blocked contacts and unknown places are left alone.
    for id in [0, 1, 3, MAX_FRIENDS as u64, u64::MAX] {
        assert!(profile.dismiss(ChatId(id)).is_err());
    }
    // A failed save keeps the contact.
    let file = dir.join("profile");
    let aside = dir.join("aside");
    fs::rename(&file, &aside).unwrap();
    fs::create_dir(&file).unwrap();
    assert!(profile.dismiss(ChatId(2)).is_err());
    assert_eq!(profile.friend(ChatId(2)).peer, PeerId(102));
    assert!(profile.friend(ChatId(2)).can_connect());
    fs::remove_dir(&file).unwrap();
    fs::rename(&aside, &file).unwrap();

    let (old, durable) = profile.dismiss(ChatId(2)).unwrap();
    assert!(old.peer == PeerId(102) && durable);
    assert!(profile.dismiss(ChatId(2)).is_err(), "only once");
    assert!(!profile.friend(ChatId(2)).can_connect());
    assert!(profile.friend(ChatId(2)).route.iter().all(|b| *b == 0));
    assert_eq!(contacts(profile.friends()), MAX_FRIENDS - 1);
    let saved = read_book(&dir, &account, &key).unwrap();
    assert_eq!(saved.friends.len(), MAX_FRIENDS - 1);
    assert!(saved.friends.iter().all(|f| f.peer != PeerId(102)));

    // The next new contact takes the free place. Then the profile is full again.
    let (contact, _other) = pair(&profile.identity, &identity());
    let peer = contact.peer();
    assert_eq!(profile.stage(&contact).unwrap().0, ChatId(2));
    assert_eq!(contacts(profile.friends()), MAX_FRIENDS);
    let (contact, _other) = pair(&profile.identity, &identity());
    assert!(profile.stage(&contact).is_err());
    drop(profile);
    let saved = open(read_book(&dir, &account, &key).unwrap(), false);
    assert_eq!(saved.friends().len(), MAX_FRIENDS);
    assert_eq!(saved.friend(ChatId(1)).bond, Some(Bond::Blocked));
    assert_eq!(saved.friend(ChatId(2)).peer, peer);
    assert_eq!(saved.friend(ChatId(3)).bond, Some(Bond::Removed));
    drop(saved);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn full_book_rejects_a_new_key_before_approval_but_accepts_a_returning_key() {
    for retained in [Some(Bond::Removed), None] {
        with_contacts(MAX_FRIENDS, retained, |worker, rx, known| {
            let mut offer = Offer::new(&worker.profile.identity).unwrap();
            let code = offer.code().unwrap();
            worker.offer = Some(offer);
            let ask = |worker: &mut Worker<'_>, caller: Identity| {
                let until = Instant::now() + Duration::from_secs(8);
                let code = Code::parse(&code).unwrap();
                let remote = std::thread::spawn(move || {
                    let pending = code.send_request(&caller, until).unwrap();
                    pending
                        .decision(until)
                        .unwrap()
                        .map(|contact| contact.start_chat(PeerId(1), until))
                });
                let offer = worker.offer.as_mut().unwrap();
                while !offer.poll(&mut worker.request_id, worker.profile.friends()) {
                    assert!(Instant::now() < until);
                    std::thread::sleep(Duration::from_millis(2));
                }
                let request = offer.requests()[0].id;
                worker.command(Ask::Answer {
                    request,
                    accept: true,
                });
                (request, remote)
            };
            let answer = |id: RequestId| {
                rx.try_iter()
                    .find_map(|event| match event {
                        Tell::Answered { request, how } if request == id => Some(how),
                        _ => None,
                    })
                    .unwrap()
            };
            let (id, remote) = ask(worker, identity());
            let reply = answer(id);
            assert_eq!(reply, Answered::ContactLimit);
            assert!(crate::view::unmade("Peer", reply).contains("contact limit"));
            assert!(remote.join().unwrap().is_none());
            assert_eq!(worker.profile.friend(ChatId(2)).bond, retained);
            worker.command(Ask::Answer {
                request: id,
                accept: true,
            });
            assert_eq!(answer(id), Answered::Gone);
            let (id, remote) = ask(worker, known);
            let until = Instant::now() + Duration::from_secs(8);
            while worker.commits.active() {
                assert!(Instant::now() < until);
                worker.poll_pairing();
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(answer(id), Answered::Accepted(ChatId(2)));
            let _session = remote.join().unwrap().unwrap().unwrap();
            assert_eq!(worker.profile.friend(ChatId(2)).bond, Some(Bond::Friend));
        });
    }
}

#[test]
fn full_book_explains_why_an_outgoing_request_cannot_be_saved() {
    with_contacts(MAX_FRIENDS, Some(Bond::Removed), |worker, _, known| {
        let (contact, _other) = pair(&worker.profile.identity, &identity());
        let why = worker.connect(contact).unwrap_err();
        assert_eq!(why, CodeProblem::ContactLimit);
        let text = crate::view::joining(crate::talks::Joining::Failed(why));
        assert!(text.contains("contact limit"));
        assert_eq!(worker.profile.friend(ChatId(2)).bond, Some(Bond::Removed));
        let (late, _other) = pair(&worker.profile.identity, &known);
        worker.profile.manage(ChatId(2), Management::Block).unwrap();
        assert_eq!(worker.connect(late), Err(CodeProblem::Blocked));
    });
}
