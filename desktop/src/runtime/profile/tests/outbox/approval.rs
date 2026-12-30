use super::invitations::{answer_call, wait};
use super::*;
use crate::link::{Answered, CodeProblem, FileAnswer, FileState, Management, RequestId};
use crate::runtime::audio::{Callback, Microphone};
use damson_transport::pairing::{Code, Contact, Waiting};
use damson_transport::voice::CallEvent;
use std::thread;

fn offer(w: &mut Worker<'_>) -> String {
    w.command(Ask::Invite);
    w.offer.as_mut().unwrap().code().unwrap()
}

fn approve(w: &mut Worker<'_>) -> RequestId {
    let request = w.offer.as_ref().unwrap().requests()[0].id;
    w.command(Ask::Answer {
        request,
        accept: true,
    });
    request
}

#[test]
fn a_silent_requester_cannot_hold_up_the_profile() {
    let (p, b, rx) = Profiles::new();
    let mut w = p.open(Some(b));
    let mut other = p.connect(&mut w);
    let mut store = Store::create(
        &p.root.join("peer"),
        EncryptedRecords::new(&random().unwrap()).unwrap(),
    )
    .unwrap();
    let (token, call) = answer_call(&mut w, &mut other, &rx, &mut store);
    let mut mic = Microphone::new(p.out.audio.clone(), call).unwrap();
    let mut silent = pending(&mut w, super::super::capacity::identity());
    let started = Instant::now();
    let id = approve(&mut w);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "approval blocked the profile"
    );
    wait(|| silent.ready());
    // The requester has the approval but withholds the confirmation.
    w.command(send(9, "still connected"));
    assert!(matches!(
        other.next_event(until(), &mut store),
        Ok(Event::Received { is_new: true, .. })
    ));
    wait(|| {
        w.poll();
        w.talks[0].sending.is_none()
    });
    for sample in 1..=12 {
        let block = [sample; damson_core::voice::SAMPLES];
        assert_eq!(mic.heard(&block), Callback::Complete);
        w.poll();
        assert!(w.pump_audio());
        // Service the peer's pulse timer while the request is pending.
        // Control packets cannot extend the wait for this block.
        let deadline = until();
        assert!(other.expire_call(deadline).unwrap().is_none());
        loop {
            match other.next_event(deadline, &mut store).unwrap() {
                Event::Call(CallEvent::Pulse(id, _)) if id == token => continue,
                Event::Call(CallEvent::Playback(id, b)) if id == token && *b == block => break,
                _ => panic!("unexpected event during approval"),
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(started.elapsed() < Duration::from_secs(2));
    w.command(Ask::GoOffline);
    assert!(silent.decision(until()).is_err());
    let mut answers = rx.try_iter().filter_map(|e| match e {
        Tell::Answered { request, how } if request == id => Some(how),
        _ => None,
    });
    assert_eq!(answers.next(), Some(Answered::Uncertain));
    assert_eq!(answers.next(), None);
    assert_eq!(w.profile.friends().len(), 1);
    drop((w, other, store));
    fs::remove_dir_all(p.root).unwrap();
}

fn exchange_codes(x: &mut Worker<'_>, y: &mut Worker<'_>) {
    x.online = true;
    y.online = true;
    let cx = offer(x);
    let cy = offer(y);
    x.command(Ask::Join {
        ticket: Ticket(1),
        code: cy,
    });
    y.command(Ask::Join {
        ticket: Ticket(2),
        code: cx,
    });
    wait(|| {
        x.poll();
        y.poll();
        [&*x, &*y].iter().all(|w| {
            !w.offer.as_ref().unwrap().requests().is_empty()
                && w.joining.as_ref().is_some_and(|(_, d)| d.asked())
        })
    });
}

fn late_reply(lower: bool) {
    let (a, mut left, ar) = Profiles::new();
    let (b, mut right, br) = Profiles::new();
    left.friends.clear();
    right.friends.clear();
    let mut x = a.open(Some(left));
    let mut y = b.open(Some(right));
    exchange_codes(&mut x, &mut y);
    let (first, last, events) =
        if (x.profile.identity.public_key() < y.profile.identity.public_key()) == lower {
            (&mut y, &mut x, ar)
        } else {
            (&mut x, &mut y, br)
        };
    approve(first);
    // Keep the first worker idle until the other profile has saved the
    // pending friend. Neither side has an active session yet.
    wait(|| {
        last.poll();
        !last.profile.friends().is_empty()
    });
    let chat = ChatId(0);
    assert_eq!(last.profile.friend(chat).bond, None);
    assert!(last.talks[0].session.is_none());
    let request = approve(last);
    assert!(
        last.offer
            .as_ref()
            .is_some_and(|o| o.requests()[0].id == request),
        "a late answer consumed the competing request"
    );
    assert!(events.try_iter().any(
        |e| matches!(e, Tell::Answered {request:r, how: Answered::AlreadyConnected} if r==request)
    ));
    wait(|| {
        first.poll();
        last.poll();
        [&*first, &*last]
            .iter()
            .all(|w| w.talks.first().is_some_and(|t| t.session.is_some()))
    });
    assert!(first.profile.friend(chat).route == last.profile.friend(chat).route);
    assert!(!events.try_iter().any(|event| matches!(
        event,
        Tell::Answered { .. } | Tell::Joined { result: Err(_), .. }
    )));
    let updated = last.offer.as_ref().unwrap().requests()[0].id;
    last.command(Ask::Answer {
        request: updated,
        accept: false,
    });
    wait(|| {
        first.poll();
        first.joining.is_none()
    });
    assert!(first.talks[0].session.is_some() && last.talks[0].session.is_some());
    drop((x, y));
    fs::remove_dir_all(a.root).unwrap();
    fs::remove_dir_all(b.root).unwrap();
}

#[test]
fn a_late_answer_while_the_lower_key_waits_for_readiness() {
    late_reply(true);
}
#[test]
fn a_late_answer_while_the_higher_key_waits_for_readiness() {
    late_reply(false);
}

fn crossed(lower_first: bool, stagger: bool) {
    let (a, mut left, ar) = Profiles::new();
    let (b, mut right, br) = Profiles::new();
    left.friends.clear();
    right.friends.clear();
    let mut x = a.open(Some(left));
    let mut y = b.open(Some(right));
    exchange_codes(&mut x, &mut y);
    let lower = x.profile.identity.public_key() < y.profile.identity.public_key();
    let started = Instant::now();
    if lower == lower_first {
        approve(&mut x);
        approve(&mut y);
    } else {
        approve(&mut y);
        approve(&mut x);
    }
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "crossed approvals blocked"
    );
    if stagger {
        // Let the lower key discard the redundant stream before the
        // other profile has collected the first approval.
        let first = if lower { &mut x } else { &mut y };
        wait(|| {
            first.poll();
            first.joining.is_none()
        });
    }
    let mut outcomes = [(0, 0); 2];
    wait(|| {
        let delay = x.poll().max(y.poll());
        for (i, events) in [&ar, &br].into_iter().enumerate() {
            for event in events.try_iter() {
                match event {
                    Tell::Answered {
                        how: Answered::Accepted(ChatId(0)),
                        ..
                    } => outcomes[i].0 += 1,
                    Tell::Joined {
                        result: Ok(ChatId(0)),
                        ..
                    } => outcomes[i].1 += 1,
                    Tell::Answered { how, .. } => panic!("answer {i} did not complete: {how:?}"),
                    Tell::Joined { result, .. } => panic!("join {i} did not complete: {result:?}"),
                    _ => (),
                }
            }
        }
        assert!(delay < Duration::from_secs(1));
        outcomes == [(1, 1); 2]
    });
    for w in [&x, &y] {
        assert_eq!(w.profile.friends().len(), 1);
        assert!(w.talks[0].session.is_some());
        assert_eq!(w.profile.friend(ChatId(0)).bond, Some(Bond::Friend));
    }
    assert!(x.profile.friend(ChatId(0)).route == y.profile.friend(ChatId(0)).route);
    x.command(send(3, "east"));
    y.command(send(4, "west"));
    let mut delivered = [0; 2];
    wait(|| {
        x.poll();
        y.poll();
        for (i, events) in [&ar, &br].into_iter().enumerate() {
            for event in events.try_iter() {
                match event {
                    Tell::Row { row, .. }
                        if matches!(row.body, Body::Mine(_, Delivery::Delivered)) =>
                    {
                        delivered[i] += 1
                    }
                    Tell::Answered { .. } | Tell::Joined { .. } => {
                        panic!("duplicate pairing result")
                    }
                    _ => (),
                }
            }
        }
        delivered == [1, 1]
    });
    x.command(Ask::GoOffline);
    y.command(Ask::GoOffline);
    drop((x, y));
    let x = a.open(None);
    let y = b.open(None);
    for w in [&x, &y] {
        let f = w.profile.friend(ChatId(0));
        assert_eq!(f.bond, Some(Bond::Friend));
        assert_eq!(
            w.profile
                .history
                .ordered_page(f.peer, None)
                .unwrap()
                .rows
                .len(),
            2
        );
        assert!(
            w.profile
                .history
                .pending(f.peer, &f.route)
                .unwrap()
                .is_empty()
        );
    }
    assert!(x.profile.friend(ChatId(0)).route == y.profile.friend(ChatId(0)).route);
    drop((x, y));
    fs::remove_dir_all(a.root).unwrap();
    fs::remove_dir_all(b.root).unwrap();
}

#[test]
fn crossed_invitations_lower_key_accepts_first() {
    crossed(true, false);
}
#[test]
fn crossed_invitations_higher_key_accepts_first() {
    crossed(false, false);
}

#[test]
fn crossed_invitations_after_the_redundant_stream_closes() {
    crossed(false, true);
}

fn pending(w: &mut Worker<'_>, identity: Identity) -> Waiting {
    let code = Code::parse(&offer(w)).unwrap();
    let peer = thread::spawn(move || code.send_request(&identity, until()).unwrap());
    wait(|| {
        w.poll();
        !w.offer.as_ref().unwrap().requests().is_empty()
    });
    peer.join().unwrap()
}

fn manage(w: &mut Worker<'_>, change: Management) {
    w.command(Ask::Manage {
        chat: ChatId(0),
        ticket: Ticket(7),
        change,
    });
}

fn replacing(w: &mut Worker<'_>, remote: Identity) -> Contact {
    w.online = true;
    let guest = pending(w, remote);
    approve(w);
    let next = guest.decision(until()).unwrap().unwrap();
    wait(|| {
        w.poll();
        !w.profile.friend(ChatId(0)).verified
    });
    assert!(w.commits.active());
    assert!(w.talks[0].session.is_none());
    next
}

#[test]
fn removal_and_blocking_stop_an_incomplete_replacement() {
    for block in [false, true] {
        let (p, b, rx) = Profiles::new();
        let mut w = p.open(Some(b));
        let next = replacing(&mut w, p.remote.clone());
        if block {
            manage(&mut w, Management::Block);
            manage(&mut w, Management::Unblock);
        } else {
            manage(&mut w, Management::Remove);
        }
        assert!(!w.commits.active());
        assert!(next.start_chat(PeerId(1), until()).is_err());
        assert!(rx.try_iter().any(|e| matches!(
            e,
            Tell::Answered {
                how: Answered::Uncertain,
                ..
            }
        )));
        assert!(w.talks[0].session.is_none());
        drop(w);
        let reopened = p.open(None);
        assert_eq!(reopened.profile.friend(ChatId(0)).bond, Some(Bond::Removed));
        drop(reopened);
        fs::remove_dir_all(p.root).unwrap();
    }
}

#[test]
fn a_new_alias_survives_the_readiness_exchange() {
    let (p, b, rx) = Profiles::new();
    let mut w = p.open(Some(b));
    let next = replacing(&mut w, p.remote.clone());
    manage(&mut w, Management::Rename("Spruce".into()));
    let other = next.start_chat(PeerId(1), until()).unwrap();
    wait(|| {
        w.poll();
        !w.commits.active()
    });
    assert!(rx.try_iter().any(|e| matches!(
        e,
        Tell::Answered {
            how: Answered::Accepted(ChatId(0)),
            ..
        }
    )));
    assert!(w.talks[0].session.is_some());
    drop((w, other));
    let reopened = p.open(None);
    assert_eq!(reopened.profile.friend(ChatId(0)).display(), "Spruce");
    drop(reopened);
    fs::remove_dir_all(p.root).unwrap();
}

#[test]
fn an_outbound_request_cannot_undo_a_later_removal() {
    let (p, b, rx) = Profiles::new();
    let mut w = p.open(Some(b));
    w.online = true;
    let mut inviter = crate::runtime::Offer::new(&p.remote).unwrap();
    let ticket = Ticket(4);
    w.command(Ask::Join {
        ticket,
        code: inviter.code().unwrap(),
    });
    let mut sequence = 0;
    wait(|| {
        inviter.poll(&mut sequence, &[]);
        w.poll();
        w.joining.as_ref().is_some_and(|(_, d)| d.asked())
    });
    manage(&mut w, Management::Remove);
    let request = inviter.requests()[0].id;
    let mut reply = crate::runtime::Offer::begin(&mut Some(inviter), request, true, &[], |_| false)
        .ok()
        .unwrap();
    wait(|| {
        w.poll();
        w.joining.is_none() && reply.result.finished()
    });
    let approval = reply.result.poll().unwrap().unwrap().ok().unwrap();
    assert!(approval.start_chat(PeerId(1), until()).is_err());
    assert_eq!(w.profile.friend(ChatId(0)).bond, Some(Bond::Removed));
    assert!(!w.commits.active());
    assert!(rx.try_iter().any(
        |e| matches!(e,Tell::Joined {ticket:id,result:Err(CodeProblem::Stopped)} if id==ticket)
    ));
    drop(w);
    fs::remove_dir_all(p.root).unwrap();
}

#[test]
fn canceling_a_deferred_invitation_keeps_the_approval_separate() {
    for stop in [Ask::Revoke, Ask::StopInviting] {
        cancel_deferred_invitation(stop);
    }
}

#[test]
fn a_code_finished_before_its_cancellation_is_withdrawn() {
    let (p, b, rx) = Profiles::new();
    let mut w = p.open(Some(b));
    w.online = true;
    w.command(Ask::Invite);
    assert!(w.offer.is_some());
    w.command(Ask::StopInviting);
    assert!(w.offer.is_none());
    let events: Vec<_> = rx
        .try_iter()
        .filter(|e| matches!(e, Tell::Invitation(_) | Tell::InvitationCanceled))
        .collect();
    assert!(matches!(
        events[..],
        [
            Tell::Invitation(Some(_)),
            Tell::Invitation(None),
            Tell::InvitationCanceled
        ]
    ));
    // The confirmation is also due when nothing is left to cancel.
    w.command(Ask::StopInviting);
    assert!(matches!(rx.try_recv(), Ok(Tell::InvitationCanceled)));
    assert!(rx.try_recv().is_err());
    drop(w);
    fs::remove_dir_all(p.root).unwrap();
}

fn cancel_deferred_invitation(stop: Ask) {
    let (p, mut b, rx) = Profiles::new();
    b.friends.clear();
    let mut w = p.open(Some(b));
    w.online = true;
    let mut guest = pending(&mut w, p.remote.clone());
    let request = approve(&mut w);
    wait(|| guest.ready());
    // An approval is the only ongoing activity on a new profile.
    assert!(w.poll() <= Duration::from_millis(32));
    w.command(Ask::Invite);
    assert!(w.offer.is_none());
    w.command(stop);
    assert!(rx.try_iter().any(|e| matches!(e, Tell::InvitationCanceled)));
    let contact = guest.decision(until()).unwrap().unwrap();
    wait(|| {
        w.poll();
        !w.profile.friends().is_empty()
    });
    assert!(w.commits.active());
    let other = contact.start_chat(PeerId(1), until()).unwrap();
    wait(|| {
        w.poll();
        !w.commits.active()
    });
    assert!(rx.try_iter().any(
        |e| matches!(e,Tell::Answered {request:r,how:Answered::Accepted(ChatId(0))} if r==request)
    ));
    assert!(w.offer.is_none());
    drop((w, other));
    fs::remove_dir_all(p.root).unwrap();
}

fn ask_to_join(x: &mut Worker<'_>, y: &mut Worker<'_>) -> Ticket {
    let ticket = Ticket(3);
    x.command(Ask::Join {
        ticket,
        code: offer(y),
    });
    wait(|| {
        x.poll();
        y.poll();
        x.joining.as_ref().is_some_and(|(_, d)| d.asked())
            && !y.offer.as_ref().unwrap().requests().is_empty()
    });
    ticket
}

enum Interruption {
    OtherFriend,
    Stop,
    Offline,
    Block,
}

fn interrupted_answer(action: Interruption) {
    let (a, mut left, rx) = Profiles::new();
    let (b, mut right, _events) = Profiles::new();
    if !matches!(action, Interruption::Block) {
        left.friends.clear();
    }
    right.friends.clear();
    let mut x = a.open(Some(left));
    let mut y = b.open(Some(right));
    x.online = true;
    y.online = true;
    let mut silent = pending(&mut x, a.remote.clone());
    let ticket = ask_to_join(&mut x, &mut y);
    let request = approve(&mut x);
    wait(|| silent.ready());
    approve(&mut y);
    wait(|| x.joining.as_mut().unwrap().1.deciding());
    drop(silent);
    wait(|| x.commits.answer_finished());
    x.poll();
    assert!(x.commits.active());
    assert!(
        !rx.try_iter()
            .any(|e| matches!(e, Tell::Answered { .. } | Tell::Joined { .. }))
    );
    x.command(Ask::Invite);
    assert!(x.offer.is_none());
    match action {
        Interruption::OtherFriend => (),
        Interruption::Stop => x.command(Ask::StopJoining { ticket }),
        Interruption::Offline => x.command(Ask::GoOffline),
        Interruption::Block => manage(&mut x, Management::Block),
    }
    let mut answers = 0;
    let mut joins = 0;
    wait(|| {
        x.poll();
        y.poll();
        for e in rx.try_iter() {
            match e {
                Tell::Answered { request: r, how } => {
                    assert!(request == r);
                    assert_eq!(how, Answered::Uncertain);
                    answers += 1;
                }
                Tell::Joined { ticket: t, result } => {
                    assert!(ticket == t);
                    match action {
                        Interruption::OtherFriend => assert_eq!(result, Ok(ChatId(0))),
                        Interruption::Block => assert_eq!(result, Ok(ChatId(1))),
                        Interruption::Stop | Interruption::Offline => {
                            assert_eq!(result, Err(CodeProblem::Uncertain))
                        }
                    }
                    joins += 1;
                }
                _ => (),
            }
        }
        answers == 1 && joins == 1
    });
    assert!(!x.commits.active());
    if !matches!(action, Interruption::Offline) {
        wait(|| {
            x.poll();
            x.offer.is_some()
        });
    } else {
        assert!(x.offer.is_none());
    }
    match action {
        Interruption::OtherFriend | Interruption::Block => {
            if matches!(action, Interruption::Block) {
                assert_eq!(x.profile.friend(ChatId(0)).bond, Some(Bond::Blocked));
            }
            assert!(x.profile.friends().last().unwrap().public == y.profile.identity.public_key());
        }
        Interruption::Stop | Interruption::Offline => assert!(x.profile.friends().is_empty()),
    }
    drop((x, y));
    fs::remove_dir_all(a.root).unwrap();
    fs::remove_dir_all(b.root).unwrap();
}

#[test]
fn a_different_inviter_cannot_confirm_a_lost_answer() {
    interrupted_answer(Interruption::OtherFriend);
    interrupted_answer(Interruption::Block);
}

#[test]
fn ending_a_join_resolves_a_lost_answer_once() {
    interrupted_answer(Interruption::Stop);
    interrupted_answer(Interruption::Offline);
}

#[test]
fn cancel_during_readiness_rejects_a_late_session() {
    let (a, mut left, rx) = Profiles::new();
    let (b, mut right, _events) = Profiles::new();
    left.friends.clear();
    right.friends.clear();
    let mut x = a.open(Some(left));
    let mut y = b.open(Some(right));
    x.online = true;
    y.online = true;
    let ticket = ask_to_join(&mut x, &mut y);
    approve(&mut y);
    wait(|| {
        x.poll();
        !x.profile.friends().is_empty()
    });
    x.command(Ask::StopJoining { ticket: Ticket(2) });
    assert!(x.commits.active());
    x.command(Ask::StopJoining { ticket });
    assert!(!x.commits.active());
    wait(|| {
        x.poll();
        y.poll();
        !y.commits.active()
    });
    assert!(x.talks[0].session.is_none());
    let results = rx
        .try_iter()
        .filter_map(|e| match e {
            Tell::Joined { ticket: t, result } if t == ticket => Some(result),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(matches!(results.as_slice(), [Err(CodeProblem::Pending)]));
    drop((x, y));
    let x = a.open(None);
    assert_eq!(x.profile.friend(ChatId(0)).bond, None);
    drop(x);
    fs::remove_dir_all(a.root).unwrap();
    fs::remove_dir_all(b.root).unwrap();
}

#[test]
fn closing_collects_only_finished_replacements_before_history_cleanup() {
    for completed in [false, true] {
        let (p, b, _rx) = Profiles::new();
        let mut w = p.open(Some(b));
        let id = ChatId(0);
        let peer = w.profile.friend(id).peer;
        let prior = w.profile.friend(id).route.clone();
        w.command(send(7, "queued before replacement"));
        let keys = w.profile.history.pending(peer, &prior).unwrap();
        assert_eq!(keys.len(), 1);
        let next = replacing(&mut w, p.remote.clone());
        if completed {
            let other = next.start_chat(PeerId(1), until()).unwrap();
            wait(|| w.commits.start_finished());
            drop(other);
        }
        let retired = w.stop_pairing();
        assert!(!w.commits.active());
        assert!(w.talks[0].session.is_none());
        assert_eq!(w.profile.history.pending(peer, &prior).unwrap().len(), 1);
        assert_eq!(retired.len(), usize::from(completed));
        w.profile.close().unwrap();
        for chat in retired {
            w.retire_queue(chat, true);
        }
        drop(w);
        let reopened = p.open(None);
        assert_eq!(reopened.profile.friend(id).route == prior, !completed);
        assert_eq!(
            reopened
                .profile
                .history
                .pending(peer, &prior)
                .unwrap()
                .len(),
            usize::from(!completed)
        );
        let row = reopened
            .profile
            .history
            .find(Key::Outgoing(keys[0]))
            .unwrap()
            .unwrap();
        assert!(row.confirmation.is_none());
        drop(reopened);
        fs::remove_dir_all(p.root).unwrap();
    }
}

#[test]
fn an_outgoing_file_reaches_disk_while_another_approval_waits() {
    let (a, mut left, events) = Profiles::new();
    let (b, mut right, incoming) = Profiles::new();
    left.friends.clear();
    right.friends.clear();
    let mut x = a.open(Some(left));
    let mut y = b.open(Some(right));
    x.online = true;
    y.online = true;
    ask_to_join(&mut x, &mut y);
    approve(&mut y);
    wait(|| {
        x.poll();
        y.poll();
        [&x, &y]
            .iter()
            .all(|w| w.talks.first().is_some_and(|t| t.session.is_some()))
    });
    let directory = || {
        let path = a.root.with_file_name(hex(&random::<16>().unwrap()));
        private_directory(&path, true).unwrap();
        path
    };
    let from = directory();
    let to = directory();
    let filename = "notes.txt";
    let path = from.join(filename);
    let bytes = (0..65_537).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    fs::write(&path, &bytes).unwrap();
    let chat = ChatId(0);
    x.command(Ask::SendFile {
        chat,
        ticket: Ticket(5),
        source: crate::runtime::measure(&path).unwrap(),
    });
    wait(|| {
        x.poll_files();
        x.poll();
        y.poll_files();
        y.poll();
        for event in incoming.try_iter() {
            if let Tell::FileOffer { offer, .. } = event {
                y.command(Ask::AnswerFile {
                    chat,
                    offer,
                    answer: FileAnswer::Save(to.clone()),
                });
                return true;
            }
        }
        false
    });
    let mut silent = pending(&mut x, a.remote.clone());
    approve(&mut x);
    wait(|| silent.ready());
    let mut sending = None;
    let mut progress = false;
    let mut confirmed = false;
    wait(|| {
        for worker in [&mut x, &mut y] {
            worker.poll_files();
            worker.poll();
        }
        for event in events.try_iter() {
            if let Tell::Row { row, .. } = event
                && let Body::File {
                    mine: true, state, ..
                } = row.body
            {
                match state {
                    FileState::Transferring(_) => sending = Some(row.id),
                    FileState::Saved(_) => {
                        assert!(fs::read(to.join(filename)).unwrap() == bytes);
                        confirmed = true;
                    }
                    FileState::Stopped(_) | FileState::Unconfirmed(_) => {
                        panic!("transfer interrupted")
                    }
                    _ => (),
                }
            }
        }
        // Fast transfers can finish between two progress notifications.
        if let Some(row) = sending.and_then(|id| x.talks[0].files.live_row(id))
            && matches!(row.body,Body::File{state:FileState::Transferring(n),..} if n>0)
        {
            assert!(x.commits.active());
            progress = true;
        }
        confirmed
    });
    assert!(progress);
    assert!(x.commits.active());
    x.command(Ask::GoOffline);
    assert!(silent.decision(until()).is_err());
    drop((x, y));
    for dir in [a.root, b.root, from, to] {
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn closing_recovers_a_result_returned_during_cancellation() {
    use crate::runtime::network::Proof;
    let (release, waiting) = sync_channel(1);
    let mut job = Proof::spawn(
        Box::new(move || {
            let _ = release.send(());
        }),
        move || {
            waiting.recv_timeout(Duration::from_secs(2)).unwrap();
            ChatId(8)
        },
    )
    .unwrap();
    assert!(job.poll().is_none());
    assert_eq!(job.stop().unwrap().unwrap(), ChatId(8));
    assert!(job.poll().is_none());
}

#[test]
fn a_saved_answer_stays_pending_when_the_surviving_join_is_someone_else() {
    use crate::link::Resume;
    let (a, mut left, rx) = Profiles::new();
    let (b, mut right, _) = Profiles::new();
    left.friends.clear();
    right.friends.clear();
    let mut x = a.open(Some(left));
    let mut y = b.open(Some(right));
    x.online = true;
    y.online = true;
    let guest = pending(&mut x, a.remote.clone());
    let ticket = ask_to_join(&mut x, &mut y);
    let request = approve(&mut x);
    let peer = guest.decision(until()).unwrap().unwrap();
    wait(|| {
        x.poll();
        x.commits.active() && !x.profile.friends().is_empty()
    });
    approve(&mut y);
    wait(|| x.joining.as_mut().unwrap().1.deciding());
    drop(peer);
    wait(|| x.commits.start_finished());
    x.poll();
    x.command(Ask::ResumePairing(0));
    for event in rx.try_iter() {
        match event {
            Tell::Unfinished(_, rows) => assert!(
                rows.is_empty(),
                "showed a retry before both attempts settled"
            ),
            Tell::Answered { .. } | Tell::Joined { .. } => {
                panic!("reported before the other identity arrived")
            }
            _ => (),
        }
    }
    let mut replies = 0;
    let mut joins = 0;
    let mut ready = false;
    wait(|| {
        x.poll();
        y.poll();
        for event in rx.try_iter() {
            match event {
                Tell::Unfinished(_, rows) => {
                    ready = rows.len() == 1 && matches!(rows[0].state, Resume::Ready(_));
                }
                Tell::Answered { request: r, how } => {
                    assert!(request == r && ready);
                    assert_eq!(how, Answered::Pending);
                    replies += 1;
                }
                Tell::Joined { ticket: t, result } => {
                    assert!(t == ticket);
                    assert_eq!(result, Ok(ChatId(1)));
                    joins += 1;
                }
                _ => (),
            }
        }
        replies == 1 && joins == 1
    });
    assert!(x.profile.friend(ChatId(0)).bond.is_none());
    assert_eq!(x.profile.friend(ChatId(1)).bond, Some(Bond::Friend));
    drop((x, y));
    fs::remove_dir_all(a.root).unwrap();
    fs::remove_dir_all(b.root).unwrap();
}
