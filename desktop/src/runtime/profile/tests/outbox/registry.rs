use super::*;
use crate::link::{CodeProblem, Problem, RelayStatus};
use crate::runtime::{
    registry::{Refresh, Source},
    routing::roster::tests::document,
};
use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
use std::sync::OnceLock;
use std::time::Duration;

fn key() -> &'static Ed25519KeyPair {
    static ROOT: OnceLock<Ed25519KeyPair> = OnceLock::new();
    ROOT.get_or_init(|| Ed25519KeyPair::generate().unwrap())
}

fn empty() -> Source {
    Source {
        root: key().public_key().as_ref().try_into().unwrap(),
        download: || Box::pin(async { Ok(document(key(), "damson-relays-v1 9\n")) }),
    }
}

fn wait(worker: &mut Worker<'_>) {
    let end = until();
    while worker.registry.as_ref().unwrap().checking() {
        assert!(Instant::now() < end);
        assert!(
            worker.poll() <= Duration::from_millis(100)
                || !worker.registry.as_ref().unwrap().checking()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn statuses(events: &Receiver<Tell>) -> Vec<RelayStatus> {
    events
        .try_iter()
        .filter_map(|m| match m {
            Tell::Relays(s) => Some(s),
            _ => None,
        })
        .collect()
}

#[test]
fn no_lookup_on_first_open_and_an_empty_list_never_creates_a_local_code() {
    use RelayStatus::{Checking, Empty};
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let (pair, mut book, rx) = Profiles::new();
    book.friends.clear();
    let mut worker = pair.open(Some(book));
    // The catalog normally writes the profile before the worker starts.
    worker.profile.save().unwrap();
    worker.registry = Some(Refresh::new(Some(empty())));
    worker.command(Ask::GoOnline);
    worker.poll();
    assert!(statuses(&rx).is_empty());
    assert!(!worker.registry.as_ref().unwrap().checking());

    worker.command(Ask::RefreshRelays);
    worker.command(Ask::Invite);
    worker.command(Ask::Join {
        ticket: Ticket(1),
        code: "unused".into(),
    });
    assert!(worker.registry.as_ref().unwrap().create);
    assert_eq!(statuses(&rx), [Checking]);
    wait(&mut worker);
    let events: Vec<_> = rx.try_iter().collect();
    assert!(events.iter().any(|e| matches!(e, Tell::Relays(Empty))));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Tell::NoInvitation(Problem::NotConnected)))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        Tell::Joined {
            ticket: Ticket(1),
            result: Err(CodeProblem::NotConnected)
        }
    )));
    assert!(worker.offer.is_none() && worker.joining.is_none());
    worker.command(Ask::RefreshRelays);
    assert_eq!(statuses(&rx), [Empty]);
    worker.command(Ask::Invite);
    assert!(worker.offer.is_none() && worker.routes.is_none());
    drop(worker);
    let reopened = pair.open(None);
    let cached = reopened.profile.relay_list(32768).unwrap().unwrap();
    assert_eq!(&cached[..32], key().public_key().as_ref());
    assert_eq!(&cached[32..], document(key(), "damson-relays-v1 9\n"));
    drop(reopened);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn going_offline_cancels_the_lookup_and_both_pending_actions() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let (pair, book, rx) = Profiles::new();
    let mut worker = pair.open(Some(book));
    worker.registry = Some(Refresh::new(Some(Source {
        download: || Box::pin(std::future::pending()),
        ..empty()
    })));
    worker.command(Ask::GoOnline);
    worker.command(Ask::RefreshRelays);
    worker.command(Ask::Invite);
    worker.command(Ask::Join {
        ticket: Ticket(2),
        code: "unused".into(),
    });
    assert_eq!(statuses(&rx), [RelayStatus::Checking]);
    worker.command(Ask::GoOffline);
    let state = worker.registry.as_ref().unwrap();
    assert!(!state.checking() && !state.create && state.join.is_none());
    let events: Vec<_> = rx.try_iter().collect();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Tell::Relays(RelayStatus::Unavailable)))
    );
    assert!(events.iter().any(|e| matches!(e, Tell::InvitationCanceled)));
    assert!(events.iter().any(|e| matches!(
        e,
        Tell::Joined {
            ticket: Ticket(2),
            result: Err(CodeProblem::Stopped)
        }
    )));
    worker.command(Ask::RefreshRelays);
    assert_eq!(statuses(&rx), [RelayStatus::Unavailable]);
    assert!(!worker.registry.as_ref().unwrap().checking());
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn failed_refresh_for_a_saved_friend_cannot_start_local_recovery() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let (pair, mut book, rx) = Profiles::new();
    book.friends[0].bond = Some(Bond::Friend);
    book.friends[0].public = vec![0xff; 32];
    let mut worker = pair.open(Some(book));
    worker.registry = Some(Refresh::new(Some(Source {
        download: || Box::pin(async { Err("offline") }),
        ..empty()
    })));
    worker.command(Ask::GoOnline);
    worker.poll();
    wait(&mut worker);
    assert_eq!(
        statuses(&rx),
        [RelayStatus::Checking, RelayStatus::Unavailable]
    );
    worker.poll();
    let talk = &worker.talks[0];
    assert!(talk.listener.is_none() && talk.dial.is_none() && talk.routed.is_none());
    assert!(worker.profile.relay_list(32768).unwrap().is_none());

    // A profile opened before the network is ready should recover without
    // opening Add Friend. A manual retry need not wait for the full backoff.
    worker
        .registry
        .as_mut()
        .unwrap()
        .elapse(Duration::from_secs(6));
    worker.poll();
    wait(&mut worker);
    assert_eq!(
        statuses(&rx),
        [RelayStatus::Checking, RelayStatus::Unavailable]
    );
    worker
        .registry
        .as_mut()
        .unwrap()
        .elapse(Duration::from_secs(6));
    worker.poll();
    assert!(statuses(&rx).is_empty());
    worker.command(Ask::Reconnect(ChatId(0)));
    wait(&mut worker);
    assert_eq!(
        statuses(&rx),
        [RelayStatus::Checking, RelayStatus::Unavailable]
    );
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn replacing_the_embedded_root_does_not_lock_out_old_profiles() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let (pair, mut book, rx) = Profiles::new();
    book.friends.clear();
    let mut worker = pair.open(Some(book));
    worker.profile.save().unwrap();
    worker.registry = Some(Refresh::new(Some(empty())));
    worker.command(Ask::GoOnline);
    worker.command(Ask::RefreshRelays);
    wait(&mut worker);
    assert_eq!(statuses(&rx), [RelayStatus::Checking, RelayStatus::Empty]);
    drop(worker);

    static REPLACEMENT: OnceLock<Ed25519KeyPair> = OnceLock::new();
    let root = REPLACEMENT.get_or_init(|| Ed25519KeyPair::generate().unwrap());
    let mut worker = pair.open(None);
    worker.registry = Some(Refresh::new(Some(Source {
        root: root.public_key().as_ref().try_into().unwrap(),
        download: || {
            Box::pin(async { Ok(document(REPLACEMENT.get().unwrap(), "damson-relays-v1 1\n")) })
        },
    })));
    worker.command(Ask::GoOnline);
    worker.command(Ask::RefreshRelays);
    wait(&mut worker);
    let response = statuses(&rx);
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
    assert_eq!(response, [RelayStatus::Checking, RelayStatus::Empty]);
}

#[test]
fn an_unknown_operator_refreshes_once_before_contact() {
    use crate::runtime::routing::{Links, Routes};
    use damson_transport::pairing::{Invitation, RelayRoute};
    use std::net::SocketAddrV4;

    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let (pair, mut book, rx) = Profiles::new();
    book.friends.clear();
    let mut worker = pair.open(Some(book));
    worker.registry = Some(Refresh::new(Some(Source {
        download: || Box::pin(async { Err("offline") }),
        ..empty()
    })));
    worker.command(Ask::GoOnline);
    let relays = [1, 2, 3, 4].map(|id| format!("https://r{id}.example.org/").parse().unwrap());
    worker.routes = Some(Routes::new(
        Links::new(relays, vec![SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1)]).unwrap(),
    ));

    worker.command(Ask::Join {
        ticket: Ticket(1),
        code: "invalid".into(),
    });
    assert!(statuses(&rx).is_empty());
    let mut offer = Invitation::create_relayed(
        &pair.remote,
        [
            RelayRoute {
                number: 1,
                endpoint: [3; 32],
            },
            RelayRoute {
                number: 9,
                endpoint: [4; 32],
            },
        ],
    )
    .unwrap();
    worker.command(Ask::Join {
        ticket: Ticket(2),
        code: offer.code().unwrap(),
    });
    assert_eq!(statuses(&rx), [RelayStatus::Checking]);
    assert!(worker.joining.is_none());
    wait(&mut worker);
    let events: Vec<_> = rx.try_iter().collect();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Tell::Relays(_)))
            .count(),
        1
    );
    assert!(events.iter().any(|e| matches!(
        e,
        Tell::Joined {
            ticket: Ticket(2),
            result: Err(CodeProblem::NotValid)
        }
    )));
    assert!(worker.joining.is_none() && worker.registry.as_ref().unwrap().join.is_none());
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}

#[test]
fn a_new_profile_can_retry_with_a_saved_list_and_stop_using_retired_relays() {
    use RelayStatus::{Checking, Empty, Ready};
    use std::net::SocketAddrV4;

    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let (pair, mut book, rx) = Profiles::new();
    book.friends.clear();
    let mut worker = pair.open(Some(book));
    worker.profile.save().unwrap();
    let key_id = empty().root;
    let active = Source {
        root: key_id,
        download: || {
            Box::pin(async {
                Ok(document(
                    key(),
                    "damson-relays-v1 7\n5 west.example.org\n8 east.example.org\n",
                ))
            })
        },
    };
    let offline = Source {
        root: key_id,
        download: || Box::pin(async { Err("offline") }),
    };
    let retired = Source {
        root: key_id,
        download: || Box::pin(async { Ok(document(key(), "damson-relays-v1 8\n5 -\n8 -\n")) }),
    };
    for (source, status) in [
        (active, Ready),
        (offline, Ready),
        (retired, Empty),
        (active, RelayStatus::Unavailable),
    ] {
        worker.registry = Some(Refresh::new(Some(source)));
        worker.command(Ask::GoOnline);
        worker.refresh_with(true, || async {
            vec![SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1)]
        });
        wait(&mut worker);
        assert_eq!(statuses(&rx), [Checking, status]);
        assert_eq!(worker.routes.is_some(), status == Ready);
        if let Some(routes) = &worker.routes {
            assert_eq!(
                routes.links.saved.operator_numbers().collect::<Vec<_>>(),
                [5, 8]
            );
        }
        drop(worker);
        worker = pair.open(None);
    }
    drop(worker);
    fs::remove_dir_all(pair.root).unwrap();
}
