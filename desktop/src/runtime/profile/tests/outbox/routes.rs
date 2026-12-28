//! Saved contacts with relay routing enabled. The relays accept TCP
//! connections and never answer, so no attempt can produce a session.
use super::*;
use crate::link::{CodeProblem, Management, Presence, Problem, Resume, Route, Row};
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

fn copy(from: &Path, to: &Path) {
    crate::runtime::vault::private_directory(to, true).unwrap();
    for file in fs::read_dir(from).unwrap() {
        let file = file.unwrap();
        fs::copy(file.path(), to.join(file.file_name())).unwrap();
    }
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

type Loss = fn(&Path);

/// Missing directory, incomplete journal and failed authentication.
const LOSSES: [(Loss, Route); 3] = [
    (|dir| fs::remove_dir_all(dir).unwrap(), Route::Missing),
    (
        |dir| {
            for file in fs::read_dir(dir).unwrap() {
                fs::remove_file(file.unwrap().path()).unwrap();
            }
        },
        Route::Damaged,
    ),
    (
        |dir| {
            for file in fs::read_dir(dir).unwrap() {
                let path = file.unwrap().path();
                let mut bytes = fs::read(&path).unwrap();
                bytes[20] ^= 1;
                fs::write(path, bytes).unwrap();
            }
        },
        Route::Damaged,
    ),
];

/// Names and contents of everything in the profile's route directories.
fn contents(pair: &Profiles) -> Vec<(PathBuf, Vec<u8>)> {
    let mut all = Vec::new();
    for dir in journals(pair) {
        for file in fs::read_dir(dir).unwrap() {
            let path = file.unwrap().path();
            let bytes = fs::read(&path).unwrap();
            all.push((path, bytes));
        }
    }
    all.sort();
    all
}

fn route(rx: &Receiver<Tell>) -> Option<Route> {
    rx.try_iter()
        .filter_map(|event| match event {
            Tell::Chats(list) => list.first().map(|chat| chat.route),
            _ => None,
        })
        .last()
}

fn future_journal(worker: &Worker<'_>) {
    let profile = &worker.profile;
    let friend = profile.friend(ChatId(0));
    record::retire(profile, friend).unwrap();
    let later = crate::runtime::network::now() as u64 + 2 * 86_400;
    record::install_at(profile, friend, later);
}

#[test]
fn a_later_routing_day_preserves_the_queue_and_reports_the_clock() {
    with_routes(Vec::new(), |pair, worker, rx| {
        accept(pair, worker);
        worker.command(Ask::GoOffline);
        worker.command(send(1, "queued"));
        future_journal(worker);
        let saved = contents(pair);
        let friend = worker.profile.friend(ChatId(0)).clone();
        let pending = |worker: &Worker<'_>| {
            worker
                .profile
                .history
                .pending(friend.peer, &friend.route)
                .unwrap()
        };
        let queued = pending(worker);
        assert_eq!(queued.len(), 1);
        worker.command(Ask::GoOnline);
        worker.poll();
        assert_eq!(route(rx), Some(Route::ClockBehind));
        assert!(worker.talks[0].routed.is_none());
        assert!(worker.talks[0].retry > Instant::now() + Duration::from_secs(30));
        worker.command(Ask::Reconnect(ChatId(0)));
        worker.poll();
        assert_eq!(worker.talks[0].route, Route::ClockBehind);
        assert!(worker.talks[0].routed.is_none());
        assert!(pending(worker) == queued && contents(pair) == saved);

        // Model a successful local check before either relay responds.
        record::retire(&worker.profile, &friend).unwrap();
        record::install(&worker.profile, &friend);
        worker.talks[0].retry = Instant::now();
        worker.poll();
        assert!(worker.talks[0].routed.is_some());
        assert_eq!(route(rx), Some(Route::Ready));
        assert!(pending(worker) == queued);
    });
}

#[test]
fn a_later_routing_day_leaves_an_unfinished_pairing_retryable() {
    with_routes(Vec::new(), |pair, worker, rx| {
        interrupt(pair, worker, CodeProblem::Pending);
        future_journal(worker);
        let saved = contents(pair);
        worker.command(Ask::GoOnline);
        let action = resume(worker, rx);
        let Resume::ClockBehind(next) = state(rx) else {
            panic!("expected a clock warning");
        };
        assert_ne!(next, action);
        worker.command(Ask::ResumePairing(next));
        worker.poll();
        assert!(matches!(state(rx), Resume::ClockBehind(id) if id != next));
        assert!(worker.talks[0].routed.is_none());
        assert_eq!(contents(pair), saved);
    });
}

#[test]
fn a_pending_contact_without_a_usable_journal_needs_a_new_code() {
    for (lose, _) in LOSSES {
        with_routes(Vec::new(), |pair, worker, rx| {
            interrupt(pair, worker, CodeProblem::Pending);
            lose(&journals(pair)[0]);
            let left = contents(pair);
            worker.command(Ask::GoOnline);
            resume(worker, rx);
            assert_eq!(state(rx), Resume::Lost);
            assert!(worker.talks[0].routed.is_none());
            assert!(contents(pair) == left);
            // The new code works, and nothing of the lost journal remains.
            accept(pair, worker);
            assert_eq!((journals(pair).len(), contents(pair).len()), (1, 2));
        });
    }
}

#[test]
fn a_friend_without_a_usable_journal_keeps_every_message() {
    for (lose, expected) in LOSSES {
        with_routes(Vec::new(), |pair, worker, rx| {
            accept(pair, worker);
            worker.command(Ask::GoOffline);
            worker.command(send(1, "queued"));
            let friend = worker.profile.friend(ChatId(0)).clone();
            let queue = |worker: &Worker<'_>| {
                let history = &worker.profile.history;
                history.pending(friend.peer, &friend.route).unwrap()
            };
            let queued = queue(worker);
            assert_eq!(queued.len(), 1);
            let saved = pair.root.join("saved");
            let dir = journals(pair).remove(0);
            copy(&dir, &saved);
            lose(&dir);
            let left = contents(pair);

            let _ = route(rx);
            worker.command(Ask::GoOnline);
            worker.poll();
            assert_eq!(route(rx), Some(expected));
            assert!(worker.talks[0].routed.is_none());
            // No early repetition. Every attempt would fail the same way.
            let wait = worker.talks[0].retry.duration_since(Instant::now());
            assert!(wait > Duration::from_secs(50));
            // Reject new sends before they can enter the outbox.
            worker.command(send(2, "refused"));
            assert!(rx.try_iter().any(|event| matches!(
                event,
                Tell::Refused {
                    ticket: Ticket(2),
                    why: Problem::NotConnected,
                    ..
                }
            )));
            assert!(queue(worker) == queued && contents(pair) == left);

            // A journal restored from a copy is used again.
            let _ = fs::remove_dir_all(&dir);
            copy(&saved, &dir);
            worker.command(Ask::Reconnect(ChatId(0)));
            worker.poll();
            assert_eq!(route(rx), Some(Route::Ready));
            assert!(worker.talks[0].routed.is_some());
            assert!(queue(worker) == queued);
        });
    }
}

#[test]
fn pairing_again_replaces_a_lost_journal_and_keeps_the_history() {
    for (lose, expected) in LOSSES {
        with_routes(Vec::new(), |pair, worker, rx| {
            accept(pair, worker);
            worker.command(Ask::GoOffline);
            worker.command(send(1, "queued"));
            let first = journals(pair).remove(0);
            lose(&first);
            worker.command(Ask::GoOnline);
            worker.poll();
            assert_eq!(route(rx), Some(expected));

            accept(pair, worker);
            worker.chats();
            assert_eq!(route(rx), Some(Route::Ready));
            let second = journals(pair);
            assert!(second.len() == 1 && second[0] != first);
            // The queued text was never sent. It must not look delivered.
            worker.command(Ask::Open(ChatId(0)));
            let rows: Vec<_> = rx
                .try_iter()
                .filter_map(|event| match event {
                    Tell::Page { rows, .. } => Some(rows),
                    _ => None,
                })
                .flatten()
                .collect();
            assert!(matches!(
                &rows[..],
                [Row { body: Body::Mine(text, Delivery::Unconfirmed), .. }] if text == "queued"
            ));
        });
    }
}

#[cfg(unix)]
#[test]
fn an_unreadable_journal_is_tried_again_without_another_pairing() {
    use std::os::unix::fs::PermissionsExt;
    with_routes(Vec::new(), |pair, worker, rx| {
        accept(pair, worker);
        worker.command(Ask::GoOffline);
        let dir = journals(pair).remove(0);
        let allow = |mode| fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
        allow(0);
        worker.command(Ask::GoOnline);
        worker.poll();
        assert_eq!(route(rx), Some(Route::Unavailable));
        let wait = worker.talks[0].retry.duration_since(Instant::now());
        assert!(wait <= Duration::from_secs(2));
        // The text can still be sent once the disk responds.
        worker.command(send(1, "queued"));
        assert!(!rx.try_iter().any(|e| matches!(e, Tell::Refused { .. })));
        allow(0o700);
        worker.talks[0].retry = Instant::now();
        worker.poll();
        // End the attempt without waiting for its deadline.
        worker.talks[0].routed.as_mut().unwrap().original.peer = PeerId(u128::MAX);
        worker.poll();
        assert_eq!(route(rx), Some(Route::Ready));
    });
}

#[test]
fn a_pairing_without_relays_can_use_them_after_an_update() {
    with_routes(Vec::new(), |pair, worker, rx| {
        let routes = worker.routes.take();
        accept(pair, worker);
        assert_eq!(journals(pair).len(), 1);
        worker.command(Ask::GoOffline);
        worker.routes = routes;
        worker.command(Ask::GoOnline);
        worker.poll();
        assert!(worker.talks[0].routed.is_some());
        assert_ne!(route(rx), Some(Route::Missing));

        worker.routes = None;
        worker.command(Ask::Manage {
            chat: ChatId(0),
            ticket: Ticket(1),
            change: Management::Remove,
        });
        assert!(journals(pair).is_empty());
    });
}

#[test]
fn a_friend_without_a_journal_still_connects_without_relays() {
    with_routes(Vec::new(), |pair, worker, rx| {
        worker.routes = None;
        accept(pair, worker);
        worker.command(Ask::GoOffline);
        fs::remove_dir_all(&journals(pair)[0]).unwrap();
        worker.command(Ask::GoOnline);
        worker.poll();
        let talk = &worker.talks[0];
        assert!(talk.listener.is_some() || talk.dial.is_some() || talk.retry > Instant::now());
        assert_eq!(route(rx), Some(Route::Ready));
        worker.command(send(1, "queued"));
        assert!(!rx.try_iter().any(|e| matches!(e, Tell::Refused { .. })));
        assert!(journals(pair).is_empty());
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
fn a_deferred_friend_waits_while_other_registrations_start() {
    with_routes(listened_for(17), |_, worker, _| {
        worker.command(Ask::GoOnline);
        worker.talks[16].retry = Instant::now() + Duration::from_secs(60);
        let start_limit = until();
        while worker.talks[..16].iter().any(|t| t.routed.is_none()) {
            assert!(Instant::now() < start_limit);
            worker.poll();
        }
        assert!(worker.talks[16].routed.is_none());
    });
}

#[test]
fn a_waiting_registration_uses_returned_slots_unless_the_friend_was_removed() {
    use crate::runtime::routing::{IDS, Offers};
    use std::task::{Context, Waker};

    for remove in [false, true] {
        with_routes(listened_for(1), |pair, worker, _| {
            let connector = worker.routes.as_ref().unwrap().links.saved.clone();
            let peer = damson_transport::pairing::RelayRoute {
                number: IDS[0],
                endpoint: *iroh::SecretKey::generate().public().as_bytes(),
            };
            let capacity = connector.available_slots();
            let end = until();
            let held: Vec<_> = (0..capacity)
                .map(|_| connector.try_connect(peer, end).unwrap())
                .collect();
            assert_eq!(connector.available_slots(), 0);

            if remove {
                worker.command(Ask::GoOnline);
                worker.poll();
                assert!(worker.talks[0].routed.is_some());
                worker.command(Ask::Manage {
                    chat: ChatId(0),
                    ticket: Ticket(1),
                    change: Management::Remove,
                });
                assert!(journals(pair).is_empty());
                drop(held);
                std::thread::sleep(Duration::from_millis(300));
                worker.poll();
                assert_eq!(connector.available_slots(), capacity);
            } else {
                // Poll once while full so the same future must resume.
                let listeners = &worker.routes.as_ref().unwrap().listeners;
                let budget = crate::runtime::routing::schedule::ticket().0.budget();
                let mut registration = Box::pin(Offers::for_reconnect(
                    &connector,
                    listeners,
                    &budget,
                    || Ok(()),
                ));
                let mut cx = Context::from_waker(Waker::noop());
                assert!(registration.as_mut().poll(&mut cx).is_pending());
                drop(held);
                while connector.available_slots() == capacity {
                    assert!(Instant::now() < end);
                    assert!(registration.as_mut().poll(&mut cx).is_pending());
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        });
    }
}

#[test]
fn expired_listener_keys_release_the_reservation_before_relay_contact() {
    use crate::runtime::routing::{IDS, Offers, schedule};
    use std::task::{Context, Poll, Waker};

    with_routes(listened_for(1), |_, worker, _| {
        let routes = worker.routes.as_ref().unwrap();
        let connector = &routes.links.saved;
        let capacity = connector.available_slots();
        let budget = schedule::ticket().0.budget();
        let mut registration = Box::pin(Offers::for_reconnect(
            connector,
            &routes.listeners,
            &budget,
            || {
                assert_eq!(connector.available_slots(), capacity - IDS.len());
                assert!(!routes.listeners.waiting());
                Err("rollover")
            },
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            registration.as_mut().poll(&mut cx),
            Poll::Ready(Err("rollover"))
        ));
        assert_eq!(connector.available_slots(), capacity);
    });
}

#[test]
fn a_manual_retry_waits_for_a_busy_listener_and_survives_a_key_change() {
    use crate::runtime::routing::IDS;

    with_routes(listened_for(1), |_, worker, _| {
        let routes = worker.routes.as_ref().unwrap();
        let connector = routes.links.saved.clone();
        let listeners = routes.listeners.clone();
        let capacity = connector.available_slots();
        let peer = damson_transport::pairing::RelayRoute {
            number: IDS[0],
            endpoint: *iroh::SecretKey::generate().public().as_bytes(),
        };
        let end = until();
        let held: Vec<_> = (0..capacity)
            .map(|_| connector.try_connect(peer, end).unwrap())
            .collect();
        worker.command(Ask::GoOnline);
        worker.command(Ask::Reconnect(ChatId(0)));
        worker.poll();
        while !listeners.waiting() {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_secs(2));
        worker.poll();
        let job = worker.talks[0]
            .routed
            .as_ref()
            .expect("a full pool ended the request");
        assert!(job.pending_retry(&Err("rollover")));
        assert!(!job.pending_retry(&Err("registration")));
        assert!(listeners.waiting());
        drop(held);
        while listeners.waiting() {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(connector.available_slots() <= capacity - IDS.len());
    });
}

#[test]
fn a_request_that_cannot_register_ends_and_keeps_the_retry_delay() {
    use crate::runtime::routing::Offers;
    use std::task::{Context, Waker};

    with_routes(listened_for(1), |_, worker, rx| {
        let chat = ChatId(0);
        let presence = |rx: &Receiver<Tell>| {
            rx.try_iter()
                .filter_map(|event| match event {
                    Tell::Chats(list) => list.iter().find(|c| c.id == chat).map(|c| c.presence),
                    _ => None,
                })
                .last()
        };
        worker.command(Ask::GoOnline);
        // Each first poll reserves four slots before waiting for a relay.
        // A spawned job alone does not establish that it has reserved them.
        let connector = worker.routes.as_ref().unwrap().links.saved.clone();
        let mut registrations = Vec::new();
        let mut cx = Context::from_waker(Waker::noop());
        let capacity = connector.available_slots();
        let width = crate::runtime::routing::IDS.len();
        assert!(capacity >= crate::runtime::profile::MAX_FRIENDS - 1 + width);
        for _ in 0..capacity / width {
            let mut registration = Box::pin(Offers::create(connector.clone()));
            assert!(registration.as_mut().poll(&mut cx).is_pending());
            registrations.push(registration);
        }
        worker.command(Ask::Reconnect(chat));
        assert_eq!(presence(rx), Some(Presence::Reconnecting));
        let limit = Instant::now() + Duration::from_secs(31);
        while worker.talks[0].reconnecting {
            assert!(Instant::now() < limit, "the request restarts without end");
            worker.poll();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(presence(rx), Some(Presence::Offline));
        assert!(worker.talks[0].routed.is_none());
        assert!(worker.talks[0].retry > Instant::now() + Duration::from_secs(1));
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

// Advance the worker to each retry without running down the network deadline.
fn fail_attempt(worker: &mut Worker<'_>, background: bool) {
    let at = worker.talks[0].retry;
    worker.reconnect(0, at);
    assert_eq!(
        worker.talks[0].routed.as_ref().unwrap().background_retry,
        background
    );
    worker.talks[0].routed.as_mut().unwrap().original.peer = PeerId(u128::MAX);
    let before = Instant::now();
    worker.reconnect(0, before);
    let after = Instant::now();
    let next = worker.talks[0].retry;
    let pause = Duration::from_secs(2);
    assert!((before + pause..=after + pause).contains(&next));
    worker.reconnect(0, next - Duration::from_millis(1));
    assert!(worker.talks[0].routed.is_none());
}

#[test]
fn offline_retries_slow_down_until_a_message_or_explicit_retry() {
    with_routes(listened_for(1), |_, worker, rx| {
        worker.command(Ask::GoOnline);
        fail_attempt(worker, false);
        fail_attempt(worker, true);
        worker.command(send(1, "Still there?"));
        assert!(worker.talks[0].retry <= Instant::now());
        assert_eq!(worker.talks[0].queued.len(), 1);
        assert!(rx.try_iter().any(|e| matches!(e, Tell::Saved { .. })));
        fail_attempt(worker, false);
        fail_attempt(worker, true);
        worker.command(Ask::Reconnect(ChatId(0)));
        assert!(worker.talks[0].retry <= Instant::now());
        fail_attempt(worker, false);
        fail_attempt(worker, true);
        worker.command(Ask::GoOffline);
        worker.command(Ask::GoOnline);
        assert!(worker.talks[0].retry <= Instant::now());
        fail_attempt(worker, false);
        assert_eq!(worker.talks[0].queued.len(), 1);
    });
}

#[test]
fn activity_near_a_background_deadline_restores_a_full_search() {
    for action in [Ask::Reconnect(ChatId(0)), send(1, "Back online?")] {
        with_routes(listened_for(1), |_, worker, _| {
            worker.command(Ask::GoOnline);
            fail_attempt(worker, false);
            worker.reconnect(0, worker.talks[0].retry);
            assert!(worker.talks[0].routed.as_ref().unwrap().background_retry);
            worker.command(action);
            worker.talks[0].routed.as_mut().unwrap().original.peer = PeerId(u128::MAX);
            worker.reconnect(0, Instant::now());
            worker.reconnect(0, worker.talks[0].retry);
            assert!(!worker.talks[0].routed.as_ref().unwrap().background_retry);
        });
    }
}
