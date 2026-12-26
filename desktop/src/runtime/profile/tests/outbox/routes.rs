//! Saved contacts with relay routing enabled. The relays accept TCP
//! connections and never answer, so no attempt can produce a session.
use super::*;
use crate::link::{CodeProblem, Management, Presence, Resume};
use crate::runtime::routing::{Links, Routes, record};
use std::net::{SocketAddrV4, UdpSocket};

fn silent_routes(relays: &[TcpListener; 4], seed: &UdpSocket) -> Routes {
    let relays = relays.each_ref().map(|relay| {
        let address = relay.local_addr().unwrap();
        format!("http://{address}/").parse().unwrap()
    });
    let port = seed.local_addr().unwrap().port();
    let seeds = vec![SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)];
    Routes::new(Links::new(relays, seeds).unwrap())
}

fn with_routes(
    friends: Vec<Friend>,
    check: impl FnOnce(&Profiles, &mut Worker<'_>, &Receiver<Tell>),
) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let relays = std::array::from_fn(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
    let seed = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let (pair, mut book, rx) = Profiles::new();
    book.friends = friends;
    let mut worker = pair.open(Some(book));
    for f in worker.profile.friends() {
        record::install(&worker.profile, f);
    }
    worker.routes = Some(silent_routes(&relays, &seed));
    check(&pair, &mut worker, &rx);
    drop(worker);
    fs::remove_dir_all(&pair.root).unwrap();
}

/// Friends with a public key above every DER-encoded profile key, so this
/// profile always takes the listening role.
fn listened_for(count: u8) -> Vec<Friend> {
    (0..count)
        .map(|i| {
            let mut f = friend(100 + u128::from(i));
            f.public = vec![0xff, i];
            f.route = Zeroizing::new(random().unwrap());
            f.bond = Some(Bond::Friend);
            f
        })
        .collect()
}

fn journals(pair: &Profiles) -> Vec<PathBuf> {
    let mut found: Vec<_> = fs::read_dir(&pair.dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            name.starts_with("route-")
        })
        .collect();
    found.sort();
    found
}

fn accept(pair: &Profiles, worker: &mut Worker<'_>) {
    let (contact, other) = super::super::capacity::pair(&worker.profile.identity, &pair.remote);
    let job = std::thread::spawn(move || other.start_chat(PeerId(1), until()).unwrap());
    assert_eq!(worker.connect(contact), Ok(ChatId(0)));
    drop(job.join().unwrap());
}

fn interrupt(pair: &Profiles, worker: &mut Worker<'_>, expected: CodeProblem) {
    let (contact, other) = super::super::capacity::pair(&worker.profile.identity, &pair.remote);
    drop(other);
    assert_eq!(worker.connect(contact), Err(expected));
}

fn state(rx: &Receiver<Tell>) -> Resume {
    rx.try_iter()
        .filter_map(|event| match event {
            Tell::Unfinished(_, rows) => rows.last().map(|row| row.state),
            _ => None,
        })
        .last()
        .unwrap()
}

fn resume(worker: &mut Worker<'_>, rx: &Receiver<Tell>) -> u64 {
    let Resume::Ready(action) = state(rx) else {
        panic!("missing recovery action")
    };
    worker.command(Ask::ResumePairing(action));
    worker.poll();
    action
}

#[test]
fn a_journal_exists_only_while_the_friendship_can_reconnect() {
    for change in [Management::Remove, Management::Block] {
        with_routes(Vec::new(), |pair, worker, _| {
            let manage = |worker: &mut Worker<'_>, change| {
                worker.command(Ask::Manage {
                    chat: ChatId(0),
                    ticket: Ticket(1),
                    change,
                })
            };
            accept(pair, worker);
            let first = journals(pair);
            assert_eq!(first.len(), 1);
            manage(worker, Management::Rename("Other".into()));
            assert_eq!(journals(pair), first);
            worker.command(Ask::GoOffline);
            worker.command(Ask::GoOnline);
            worker.poll();
            assert!(worker.talks[0].routed.is_some());
            manage(worker, change);
            assert!(worker.talks[0].routed.is_none());
            assert!(journals(pair).is_empty());
            worker.talks[0].retry = Instant::now();
            worker.poll();
            assert!(worker.talks[0].routed.is_none());
        });
    }
}

#[test]
fn a_new_pairing_replaces_the_journal_only_after_activation() {
    with_routes(Vec::new(), |pair, worker, _| {
        accept(pair, worker);
        let first = journals(pair);
        worker.command(Ask::GoOffline);
        // The peer disconnects before the readiness exchange completes.
        interrupt(pair, worker, CodeProblem::Uncertain);
        assert_eq!(journals(pair), first);
        accept(pair, worker);
        let second = journals(pair);
        assert_eq!(second.len(), 1);
        assert!(second != first);
    });
}

#[test]
fn a_pending_contact_keeps_the_journal_of_its_latest_pairing() {
    with_routes(Vec::new(), |pair, worker, rx| {
        interrupt(pair, worker, CodeProblem::Pending);
        let first = journals(pair);
        assert_eq!(first.len(), 1);
        worker.command(Ask::GoOnline);
        worker.poll();
        assert!(worker.talks[0].routed.is_none());
        let action = resume(worker, rx);
        assert!(worker.talks[0].routed.is_some());
        // A second pairing with the same key ends the attempt in progress.
        interrupt(pair, worker, CodeProblem::Pending);
        assert!(worker.talks[0].routed.is_none());
        let second = journals(pair);
        assert_eq!(second.len(), 1);
        assert!(second != first);
        worker.command(Ask::GoOffline);
        assert!(matches!(state(rx), Resume::Ready(next) if next != action));
        accept(pair, worker);
        assert_eq!(journals(pair).len(), 1);
    });
}

#[test]
fn a_missing_journal_is_reported_and_never_recreated() {
    with_routes(Vec::new(), |pair, worker, rx| {
        interrupt(pair, worker, CodeProblem::Pending);
        let dir = journals(pair).remove(0);
        for file in fs::read_dir(&dir).unwrap() {
            fs::remove_file(file.unwrap().path()).unwrap();
        }
        worker.command(Ask::GoOnline);
        resume(worker, rx);
        assert!(matches!(state(rx), Resume::Unavailable(_)));
        assert!(worker.talks[0].routed.is_none());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    });
}

#[test]
fn a_contact_without_a_journal_is_not_saved() {
    with_routes(Vec::new(), |pair, worker, _| {
        let actual = std::mem::replace(&mut worker.profile.dir, pair.root.join("absent"));
        interrupt(pair, worker, CodeProblem::Uncertain);
        worker.profile.dir = actual;
        assert!(worker.profile.friends().is_empty());
        assert!(journals(pair).is_empty());
    });
}

#[test]
fn the_local_search_limit_does_not_apply_to_a_relay_attempt() {
    with_routes(Vec::new(), |pair, worker, rx| {
        interrupt(pair, worker, CodeProblem::Pending);
        worker.command(Ask::GoOnline);
        resume(worker, rx);
        // A session can be waiting in this job. Dropping it would leave the
        // contact pending here and accepted at the other end.
        worker.reconnect(0, Instant::now() + Duration::from_secs(60));
        assert!(worker.talks[0].routed.is_some());
        assert_eq!(state(rx), Resume::Trying);
    });
}

#[test]
fn a_request_that_cannot_register_ends_and_keeps_the_retry_delay() {
    // Sixteen registrations take every slot of the connector. The next one
    // fails at once.
    with_routes(listened_for(17), |_, worker, rx| {
        let last = ChatId(16);
        let presence = |rx: &Receiver<Tell>| {
            rx.try_iter()
                .filter_map(|event| match event {
                    Tell::Chats(list) => list.iter().find(|c| c.id == last).map(|c| c.presence),
                    _ => None,
                })
                .last()
        };
        worker.command(Ask::GoOnline);
        worker.talks[16].retry = Instant::now() + Duration::from_secs(60);
        let start_limit = until();
        while worker.talks[..16].iter().any(|t| t.routed.is_none()) {
            assert!(Instant::now() < start_limit);
            worker.poll();
        }
        // Let each registration reserve its slots.
        std::thread::sleep(Duration::from_millis(200));
        worker.command(Ask::Reconnect(last));
        assert_eq!(presence(rx), Some(Presence::Reconnecting));
        let limit = until();
        while worker.talks[16].reconnecting {
            assert!(Instant::now() < limit, "the request restarts without end");
            worker.poll();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(presence(rx), Some(Presence::Offline));
        assert!(worker.talks[16].routed.is_none());
        assert!(worker.talks[16].retry > Instant::now() + Duration::from_secs(1));
    });
}

#[test]
fn a_lost_connection_is_not_a_user_request() {
    with_routes(listened_for(1), |_, worker, _| {
        worker.command(Ask::GoOnline);
        worker.disconnect(0);
        assert!(worker.talks[0].reconnecting && !worker.talks[0].requested);
        worker.command(Ask::Reconnect(ChatId(0)));
        assert!(worker.talks[0].requested);
        worker.poll();
        assert!(worker.talks[0].routed.is_some() && !worker.talks[0].requested);
        worker.command(Ask::Reconnect(ChatId(0)));
        worker.command(Ask::GoOffline);
        assert!(!worker.talks[0].requested);
    });
}

#[test]
fn creating_a_code_can_be_canceled_and_repeated() {
    with_routes(Vec::new(), |_, worker, rx| {
        let creating = |w: &Worker<'_>| w.routes.as_ref().unwrap().creating.is_some();
        worker.command(Ask::GoOnline);
        for _ in 0..3 {
            worker.command(Ask::Invite);
            assert!(creating(worker));
            // Creation reports its result without another command.
            assert!(worker.poll() <= Duration::from_millis(32));
            worker.command(Ask::StopInviting);
            assert!(!creating(worker) && worker.offer.is_none());
            worker.poll();
            let events: Vec<_> = rx
                .try_iter()
                .filter(|e| {
                    matches!(
                        e,
                        Tell::Invitation(_) | Tell::InvitationCanceled | Tell::NoInvitation(_)
                    )
                })
                .collect();
            assert!(matches!(events[..], [Tell::InvitationCanceled]));
        }
    });
}

#[test]
fn a_second_click_passes_its_priority_to_the_next_attempt() {
    let mut searched = listened_for(1);
    // A key below every DER-encoded profile key selects the searching role.
    searched[0].public = vec![0, 1];
    with_routes(searched, |_, worker, _| {
        worker.command(Ask::GoOnline);
        worker.command(Ask::Reconnect(ChatId(0)));
        worker.poll();
        // Admission to the directory schedule serves the first click.
        std::thread::sleep(Duration::from_millis(200));
        worker.command(Ask::Reconnect(ChatId(0)));
        let job = worker.talks[0].routed.as_mut().unwrap();
        // End the attempt without waiting for its deadline.
        job.original.peer = PeerId(u128::MAX);
        worker.reconnect(0, Instant::now());
        assert!(worker.talks[0].routed.is_none() && worker.talks[0].requested);
        worker.reconnect(0, Instant::now());
        assert!(worker.talks[0].routed.is_some() && !worker.talks[0].requested);
    });
}
