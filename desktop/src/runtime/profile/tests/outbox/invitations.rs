use super::*;
use crate::link::{Answered, CodeProblem, FileAnswer, FileName, RequestId};
use crate::runtime::Offer;
use crate::runtime::audio::{Callback, Microphone, Speaker};
use damson_transport::voice::CallEvent;
use damson_transport::{FileEvent, pairing::Code};
use std::thread;

pub(super) fn wait(mut ready: impl FnMut() -> bool) {
    let end = until();
    while !ready() {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(2));
    }
}

fn request(
    w: &mut Worker<'_>,
    caller: Identity,
) -> (
    RequestId,
    thread::JoinHandle<std::io::Result<Option<Session>>>,
) {
    let mut offer = w
        .offer
        .take()
        .unwrap_or_else(|| Offer::new(&w.profile.identity).unwrap());
    let code = Code::parse(&offer.code().unwrap()).unwrap();
    let join = thread::spawn(move || {
        let reply = code.send_request(&caller, until()).unwrap();
        reply
            .decision(until())
            .map(|accepted| accepted.map(|c| c.start_chat(PeerId(1), until()).unwrap()))
    });
    wait(|| offer.poll(&mut w.request_id, w.profile.friends()));
    let id = offer.requests().last().unwrap().id;
    w.offer = Some(offer);
    (id, join)
}

pub(super) fn answer_call(
    w: &mut Worker<'_>,
    other: &mut Session,
    rx: &Receiver<Tell>,
    store: &mut Store,
) -> (damson_transport::voice::CallId, crate::link::CallId) {
    let token = other.ring(until()).unwrap();
    wait(|| w.receive(0));
    let call = rx
        .try_iter()
        .find_map(|e| match e {
            Tell::Call(state) => Some(state.id),
            _ => None,
        })
        .unwrap();
    w.command(Ask::AnswerCall(call));
    assert!(matches!(
        other.next_event(until(), store),
        Ok(Event::Call(CallEvent::Connected(id))) if id == token
    ));
    // Each end sends a pulse as soon as it is connected.
    wait(|| w.receive(0));
    wait(|| w.receive(0));
    assert!(matches!(
        other.next_event(until(), store),
        Ok(Event::Call(CallEvent::Pulse(id, _))) if id == token
    ));
    (token, call)
}

#[test]
fn only_dialing_or_answering_limits_transfers_in_other_chats() {
    let (p, b, rx) = Profiles::new();
    let mut w = p.open(Some(b));
    let mut other = p.connect(&mut w);
    let mut store = Store::create(
        &p.root.join("peer"),
        EncryptedRecords::new(&random().unwrap()).unwrap(),
    )
    .unwrap();
    let limits = |w: &Worker| [0, 1].map(|chat| w.in_call_elsewhere(ChatId(chat)));
    let state = |rx: &Receiver<Tell>| {
        rx.try_iter()
            .filter_map(|e| match e {
                Tell::Call(state) => Some(state.id),
                _ => None,
            })
            .last()
            .unwrap()
    };
    assert_eq!(limits(&w), [false, false]);

    // Ringing, then declined.
    other.ring(until()).unwrap();
    wait(|| w.receive(0));
    assert_eq!(limits(&w), [false, false]);
    w.command(Ask::EndCall(state(&rx)));
    assert_eq!(limits(&w), [false, false]);
    assert!(matches!(
        other.next_event(until(), &mut store),
        Ok(Event::Call(CallEvent::Ended(_)))
    ));
    wait(|| w.receive(0));

    // Answered here, then ended by the other side.
    let token = other.ring(until()).unwrap();
    wait(|| w.receive(0));
    w.command(Ask::AnswerCall(state(&rx)));
    assert_eq!(limits(&w), [false, true]);
    assert!(matches!(
        other.next_event(until(), &mut store),
        Ok(Event::Call(CallEvent::Connected(_)))
    ));
    wait(|| w.receive(0));
    assert_eq!(limits(&w), [false, true]);
    other.hang_up(token, until()).unwrap();
    wait(|| {
        w.receive(0);
        w.media.is_none()
    });
    assert_eq!(limits(&w), [false, false]);
    wait(|| {
        w.pump_audio();
        w.draining.is_none()
    });

    // Called from here, then declined by the other side.
    let ask = Ask::Call {
        chat: ChatId(0),
        ticket: Ticket(9),
    };
    p.out.audio.stop_if_needed(&ask);
    w.command(ask);
    assert_eq!(limits(&w), [false, true]);
    let theirs = loop {
        match other.next_event(until(), &mut store).unwrap() {
            Event::Call(CallEvent::Incoming(token)) => break token,
            Event::Call(_) => {}
            _ => panic!("unexpected event"),
        }
    };
    other.hang_up(theirs, until()).unwrap();
    wait(|| {
        w.receive(0);
        w.media.is_none()
    });
    assert_eq!(limits(&w), [false, false]);
    drop((w, other, store));
    fs::remove_dir_all(&p.root).unwrap();
}

#[test]
fn a_late_accept_keeps_the_call_and_the_outstanding_receipt() {
    let (p, b, rx) = Profiles::new();
    let mut w = p.open(Some(b));
    let (request, join) = request(&mut w, p.remote.clone());
    // The existing conversation reconnects while the request is visible.
    let mut other = p.connect(&mut w);
    let chat = ChatId(0);
    let route = w.profile.friend(chat).route.clone();
    let mut store = Store::create(
        &p.root.join("peer"),
        EncryptedRecords::new(&random().unwrap()).unwrap(),
    )
    .unwrap();
    let (token, call) = answer_call(&mut w, &mut other, &rx, &mut store);
    let mut mic = Microphone::new(p.out.audio.clone(), call).unwrap();
    let mut speaker = Speaker::new(p.out.audio.clone(), call).unwrap();
    let mut exchange = |w: &mut Worker<'_>, other: &mut Session, store: &mut Store, sample| {
        let block = [sample; damson_core::voice::SAMPLES];
        assert_eq!(mic.heard(&block), Callback::Complete);
        assert!(w.pump_audio());
        assert!(matches!(
            other.next_event(until(), store),
            Ok(Event::Call(CallEvent::Playback(id, samples))) if id == token && *samples == block
        ));
    };
    exchange(&mut w, &mut other, &mut store, 60);
    w.command(send(7, "waiting"));
    let key = w.talks[0].sending.unwrap();
    assert!(matches!(
        other.next_event(until(), &mut store),
        Ok(Event::Received { is_new: true, .. })
    ));
    w.command(Ask::Answer {
        request,
        accept: true,
    });
    let kept = w.media.is_some()
        && w.profile.friend(chat).verified
        && w.profile.friend(chat).route == route;
    assert!(kept, "a duplicate approval interrupted the original chat");
    exchange(&mut w, &mut other, &mut store, 75);
    assert_eq!(w.talks[0].sending, Some(key));
    assert!(
        w.profile
            .history
            .find(Key::Outgoing(key))
            .unwrap()
            .unwrap()
            .confirmation
            .is_none()
    );
    assert_eq!(w.offer.as_ref().unwrap().requests()[0].id, request);
    assert!(!join.is_finished());
    assert!(rx.try_iter().any(|e| matches!(
        e, Tell::Answered {request: id, how: Answered::AlreadyConnected} if id == request
    )));
    w.command(Ask::Answer {
        request,
        accept: false,
    });
    assert!(join.join().unwrap().unwrap().is_none());
    wait(|| {
        w.receive(0);
        w.talks[0].sending.is_none()
    });
    assert_eq!(
        w.profile
            .history
            .find(Key::Outgoing(key))
            .unwrap()
            .unwrap()
            .confirmation,
        Some(key)
    );
    let receipts = rx.try_iter().filter(|e| {
        matches!(e, Tell::Row { row, .. } if matches!(row.body, Body::Mine(_,Delivery::Delivered)))
    });
    assert_eq!(receipts.count(), 1);
    // Prime the playback buffer on the same call after the stale acceptance.
    for value in [19, 20] {
        assert!(
            other
                .voice(
                    token,
                    Box::new([value; damson_core::voice::SAMPLES]),
                    until()
                )
                .unwrap()
        );
        wait(|| w.receive(0));
    }
    for value in [19, 20] {
        let mut block = [0; damson_core::voice::SAMPLES];
        assert_eq!(speaker.play(&mut block), Callback::Complete);
        assert_eq!(block, [value; damson_core::voice::SAMPLES]);
    }
    w.profile.close().unwrap();
    drop((w, other, store));
    let w = p.open(None);
    assert!(w.profile.friend(chat).verified && w.profile.friend(chat).route == route);
    assert_eq!(
        w.profile
            .history
            .find(Key::Outgoing(key))
            .unwrap()
            .unwrap()
            .confirmation,
        Some(key)
    );
    drop(w);
    fs::remove_dir_all(p.root).unwrap();
}

#[test]
fn a_second_invitation_cannot_replace_the_session_saving_a_file() {
    let (p, b, rx) = Profiles::new();
    let mut w = p.open(Some(b));
    let mut other = p.connect(&mut w);
    let folder = p.root.with_file_name(hex(&random::<16>().unwrap()));
    private_directory(&folder, true).unwrap();
    let mut store = Store::create(
        &p.root.join("peer"),
        EncryptedRecords::new(&random().unwrap()).unwrap(),
    )
    .unwrap();
    let chat = ChatId(0);
    let key = w.profile.friend(chat).route.clone();
    let file = other
        .offer_file(FileName::new("note.txt").unwrap(), 4, until())
        .unwrap();
    wait(|| w.receive(0));
    let offer = rx
        .try_iter()
        .find_map(|e| match e {
            Tell::FileOffer { offer, .. } => Some(offer),
            _ => None,
        })
        .unwrap();
    w.command(Ask::AnswerFile {
        chat,
        offer,
        answer: FileAnswer::Save(folder.clone()),
    });
    wait(|| {
        w.poll_files();
        w.talks[0].files.active()
    });
    assert!(matches!(
        other.next_event(until(), &mut store),
        Ok(Event::File(FileEvent::Accepted(_)))
    ));
    // The guest only learns the inviter's identity after approval.
    let (contact, peer) = super::super::capacity::pair(&w.profile.identity, &p.remote);
    let start = thread::spawn(move || peer.start_chat(PeerId(1), until()));
    let result = w.connect(contact);
    let peer = start.join().unwrap();
    assert_eq!(result, Err(CodeProblem::AlreadyConnected));
    assert!(peer.is_err());
    assert!(
        w.talks[0].files.active()
            && w.profile.friend(chat).route == key
            && w.profile.friend(chat).verified
    );
    other
        .send_file_chunk(file, b"note".to_vec(), until())
        .unwrap();
    wait(|| {
        w.receive(0);
        w.poll_files();
        matches!(
            other.poll_event(until(), &mut store).unwrap(),
            Some(Event::File(FileEvent::Progress { written: 4, .. }))
        )
    });
    other.end_file(file, until()).unwrap();
    wait(|| {
        w.receive(0);
        w.poll_files();
        matches!(
            other.poll_event(until(), &mut store).unwrap(),
            Some(Event::File(FileEvent::Saved(_)))
        )
    });
    assert_eq!(fs::read(folder.join("note.txt")).unwrap(), b"note");
    drop((w, other, store));
    fs::remove_dir_all(folder).unwrap();
    fs::remove_dir_all(p.root).unwrap();
}

#[test]
fn a_different_key_can_pair_while_a_namesake_is_connected() {
    let (p, b, rx) = Profiles::new();
    let mut w = p.open(Some(b));
    let other = p.connect(&mut w);
    let (duplicate, waiting) = request(&mut w, p.remote.clone());
    w.command(Ask::Answer {
        request: duplicate,
        accept: true,
    });
    let (request, join) = request(&mut w, super::super::capacity::identity());
    w.command(Ask::Answer {
        request,
        accept: true,
    });
    wait(|| {
        w.poll();
        !w.commits.active()
    });
    let second = join.join().unwrap().unwrap().unwrap();
    assert!(waiting.join().unwrap().is_err());
    assert!(rx.try_iter().any(|e| matches!(
        e,
        Tell::Answered {
            how: Answered::Accepted(ChatId(1)),
            ..
        }
    )));
    assert!(w.profile.friend(ChatId(0)).verified && w.talks[0].session.is_some());
    drop((other, second, w));
    fs::remove_dir_all(p.root).unwrap();
}

#[test]
fn a_receipt_before_the_close_survives_pairing_again() {
    repair_after_close(false);
}

#[test]
fn a_receipt_and_a_final_reply_survive_pairing_again() {
    repair_after_close(true);
}

fn repair_after_close(reply: bool) {
    let (p, b, _) = Profiles::new();
    let mut w = p.open(Some(b));
    let mut other = p.connect(&mut w);
    let chat = ChatId(0);
    let prior = w.profile.friend(chat).route.clone();
    let (contact, peer) = super::super::capacity::pair(&w.profile.identity, &p.remote);
    let mut store = Store::create(
        &p.root.join("peer"),
        EncryptedRecords::new(&random().unwrap()).unwrap(),
    )
    .unwrap();
    w.command(send(3, "before the close"));
    let key = w.talks[0].sending.unwrap();
    assert!(matches!(
        other.next_event(until(), &mut store),
        Ok(Event::Received { is_new: true, .. })
    ));
    // Queue the receipt and optional reply before closing the original session.
    let incoming = reply.then(|| {
        let reply = other
            .send("last reply".into(), until(), &mut store)
            .unwrap();
        Key::Incoming(damson_core::IncomingKey {
            sender: key.recipient,
            message: reply.message,
        })
    });
    drop((other, store));
    let session = w.talks[0].session.as_mut().unwrap();
    assert!(session.wait_readable(until()).unwrap());
    if reply {
        // A text burst should not hide the final receipt, reply or close.
        w.talks[0].incoming_text.charge(until(), 1);
    }
    let start = thread::spawn(move || peer.start_chat(PeerId(1), until()));
    assert_eq!(w.connect(contact), Ok(chat));
    let peer = start.join().unwrap().unwrap();
    assert!(w.profile.friend(chat).route != prior && !w.profile.friend(chat).verified);
    assert!(w.talks[0].session.is_some());
    let entry = w.profile.history.find(Key::Outgoing(key)).unwrap().unwrap();
    assert_eq!(entry.confirmation, Some(key));
    if let Some(incoming) = incoming {
        let reply = w.profile.history.find(incoming).unwrap().unwrap();
        assert_eq!(reply.text(), Some("last reply"));
    }
    drop((w, peer));
    fs::remove_dir_all(p.root).unwrap();
}

#[test]
fn watching_is_bound_to_the_announced_source_and_the_connected_call() {
    use crate::link::{CallId, Casting};
    use damson_core::voice::screen::{Screen, View};
    let (p, b, rx) = Profiles::new();
    let mut w = p.open(Some(b));
    let mut other = p.connect(&mut w);
    let mut store = Store::create(
        &p.root.join("peer"),
        EncryptedRecords::new(&random().unwrap()).unwrap(),
    )
    .unwrap();
    let (token, call) = answer_call(&mut w, &mut other, &rx, &mut store);
    assert!(
        rx.try_iter()
            .any(|e| matches!(e, Tell::Sharing{state,..} if state.available))
    );
    let (tx, queue) = sync_channel(1);
    let start = Ask::StartSharing {
        call,
        audio: false,
        owner: 0,
    };
    assert!(p.out.audio.submit(&tx, start).is_ok());
    // A full command queue still revokes a pending picker immediately.
    assert!(p.out.audio.submit(&tx, Ask::StopSharing(call)).is_err());
    assert!(!p.out.audio.sharing(call));
    w.command(queue.try_recv().unwrap());
    assert!(
        !rx.try_iter()
            .any(|e| matches!(e,Tell::Sharing{state,..} if state.local!=Casting::Off))
    );
    assert!(
        other
            .screen(
                token,
                Screen::Offer {
                    share: 1,
                    audio: false
                },
                until()
            )
            .unwrap()
    );
    wait(|| w.receive(0));
    assert!(rx.try_iter().any(|e|matches!(e,Tell::Sharing{state,..} if !state.watching && state.remote.is_some_and(|s|s.id==1))));
    let watch = |call, share, watch| Ask::WatchScreen { call, share, watch };
    w.command(watch(CallId::Mine(Ticket(7)), 1, true));
    w.command(watch(call, 2, true));
    assert!(
        !rx.try_iter()
            .any(|e| matches!(e,Tell::Sharing{state,..} if state.watching))
    );
    w.command(watch(call, 1, true));
    let expected = View { share: 1, watch: 1 };
    assert!(matches!(other.next_event(until(),&mut store),
        Ok(Event::Call(CallEvent::Screen(_,Screen::Watch(view)))) if view==expected));
    w.command(Ask::ScreenShown {
        call,
        share: 1,
        frame: 1,
    });
    w.command(watch(call, 1, false));
    assert!(matches!(other.next_event(until(),&mut store),
        Ok(Event::Call(CallEvent::Screen(_,Screen::Leave(view)))) if view==expected));
    assert!(other.picture(token, expected, vec![1]).is_err());
    other.hang_up(token, until()).unwrap();
    wait(|| {
        w.receive(0);
        w.media.is_none()
    });
    drop((w, other, store));
    fs::remove_dir_all(&p.root).unwrap();
}

#[test]
fn a_rate_limited_watch_follows_without_another_click() {
    use damson_core::voice::screen::{Screen, View};
    let (p, b, rx) = Profiles::new();
    let mut w = p.open(Some(b));
    let mut other = p.connect(&mut w);
    let mut store = Store::create(
        &p.root.join("peer"),
        EncryptedRecords::new(&random().unwrap()).unwrap(),
    )
    .unwrap();
    let (token, call) = answer_call(&mut w, &mut other, &rx, &mut store);
    let (share, audio) = (1, false);
    let offer = Screen::Offer { share, audio };
    assert!(other.screen(token, offer, until()).unwrap());
    wait(|| w.receive(0));
    let click = |watch| Ask::WatchScreen { call, share, watch };
    let watching = || {
        rx.try_iter().filter_map(|e| match e {
            Tell::Sharing { state, .. } => Some(state.watching),
            _ => None,
        })
    };
    let mut views = 0;
    // Click until a request has to wait. The view shows it all the same.
    loop {
        w.command(click(true));
        assert_eq!(watching().last(), Some(true));
        if !other
            .wait_readable(Instant::now() + Duration::from_millis(50))
            .unwrap()
        {
            break;
        }
        views += 1;
        assert!(views < 40, "nothing waits");
        w.command(click(false));
        assert_eq!(watching().last(), Some(false));
        for packet in [Screen::Watch, Screen::Leave] {
            let expected = packet(View {
                share,
                watch: views,
            });
            assert!(matches!(other.next_event(until(), &mut store),
                Ok(Event::Call(CallEvent::Screen(_, packet))) if packet == expected));
        }
    }
    // Leaving withdraws the waiting request, so nothing is sent for it.
    w.command(click(false));
    assert_eq!(watching().last(), Some(false));
    thread::sleep(Duration::from_millis(300));
    assert!(w.pump_audio());
    let soon = Instant::now() + Duration::from_millis(50);
    assert!(!other.wait_readable(soon).unwrap());

    // Use up the new allowance, then only pump.
    let mut next = |other: &mut Session| {
        let event = other.next_event(until(), &mut store);
        let Ok(Event::Call(CallEvent::Screen(_, packet))) = event else {
            panic!()
        };
        packet
    };
    w.command(click(true));
    assert!(
        next(&mut other)
            == Screen::Watch(View {
                share,
                watch: views + 1
            })
    );
    w.command(click(false));
    assert!(
        next(&mut other)
            == Screen::Leave(View {
                share,
                watch: views + 1
            })
    );
    w.command(click(true));
    wait(|| {
        assert!(w.pump_audio());
        other.readable_now().unwrap()
    });
    assert!(
        next(&mut other)
            == Screen::Watch(View {
                share,
                watch: views + 2
            })
    );
    assert_eq!(watching().last(), Some(true));
    drop((w, other, store));
    fs::remove_dir_all(&p.root).unwrap();
}

#[test]
fn files_in_other_chats_leave_less_room_during_a_call() {
    use damson_core::file::{CHUNK_BYTES, FileName as Name};
    let (p, mut book, rx) = Profiles::new();
    let second = super::super::capacity::identity();
    let mut contact = friend(9);
    contact.bond = Some(Bond::Friend);
    contact.public = second.public_key().to_vec();
    book.friends.push(contact);
    let mut w = p.open(Some(book));
    let mut store = Store::create(
        &p.root.join("peer"),
        EncryptedRecords::new(&random().unwrap()).unwrap(),
    )
    .unwrap();
    let mut other = p.connect(&mut w);
    let (ours, mut third) = p.sessions(&w, 1, &second);
    w.talks[1].session = Some(ours);
    answer_call(&mut w, &mut other, &rx, &mut store);

    let start = |w: &mut Worker<'_>, i: usize, friend: &mut Session, store: &mut Store| {
        let session = w.talks[i].session.as_mut().unwrap();
        let name = Name::new("example.bin").unwrap();
        let file = session
            .offer_file(name, 99 * CHUNK_BYTES as u64, until())
            .unwrap();
        let offered = friend.next_event(until(), store);
        let Ok(Event::File(FileEvent::Offered { file: offered, .. })) = offered else {
            panic!()
        };
        friend.accept_file(offered, until()).unwrap();
        let answer = session.next_event(until(), &mut w.profile.history);
        assert!(matches!(answer, Ok(Event::File(FileEvent::Accepted(_)))));
        (file, offered)
    };
    let room = |w: &Worker<'_>, file| w.talks[0].session.as_ref().unwrap().file_allowance(file);
    let (file, offered) = start(&mut w, 0, &mut other, &mut store);
    // Once quick confirmations have shown that voice isn't held up, a second
    // chunk may follow an unconfirmed one.
    let known = (1..50).any(|sent| {
        wait(|| room(&w, file) > 0);
        let session = w.talks[0].session.as_mut().unwrap();
        session
            .send_file_chunk(file, vec![1; CHUNK_BYTES], until())
            .unwrap();
        thread::sleep(Session::CALL_FILE_INTERVAL);
        w.share_uplink(0);
        if room(&w, file) == CHUNK_BYTES {
            return true;
        }
        let chunk = other.next_event(until(), &mut store);
        assert!(matches!(chunk, Ok(Event::File(FileEvent::Chunk { .. }))));
        other
            .file_written(offered, sent * CHUNK_BYTES as u64, until())
            .unwrap();
        let session = w.talks[0].session.as_mut().unwrap();
        let progress = session.next_event(until(), &mut w.profile.history);
        assert!(matches!(
            progress,
            Ok(Event::File(FileEvent::Progress { .. }))
        ));
        false
    });
    assert!(known, "never more than one chunk");
    start(&mut w, 1, &mut third, &mut store);
    w.share_uplink(0);
    assert_eq!(room(&w, file), 0, "each file has one chunk on its way");
    w.talks[1].session = None;
    w.share_uplink(0);
    assert_eq!(room(&w, file), CHUNK_BYTES);
    drop((w, other, third, store));
    fs::remove_dir_all(&p.root).unwrap();
}
