use super::super::capacity::pair;
use super::*;

fn interrupted(x: &mut Worker<'_>, y: &mut Worker<'_>) {
    let (a, b) = pair(&x.profile.identity, &y.profile.identity);
    let chat = ChatId(0);
    assert_eq!(x.profile.stage(&a).unwrap().0, chat);
    assert_eq!(y.profile.stage(&b).unwrap().0, chat);
    assert!(x.profile.friend(chat).route == y.profile.friend(chat).route);
}

#[test]
fn an_unfinished_introduction_does_not_publish_an_offer_on_reopen() {
    let (a, mut left, _rx) = Profiles::new();
    let (b, mut right, _ry) = Profiles::new();
    left.friends.clear();
    right.friends.clear();
    let mut x = a.open(Some(left));
    let mut y = b.open(Some(right));
    interrupted(&mut x, &mut y);
    drop((x, y));
    let mut x = a.open(None);
    let mut y = b.open(None);
    y.root = &a.root;
    for worker in [&mut x, &mut y] {
        assert!(worker.profile.friend(ChatId(0)).bond.is_none());
        worker.command(Ask::GoOnline);
        worker.poll();
        assert!(
            worker.talks[0].listener.is_none(),
            "published without a retry"
        );
        assert!(worker.talks[0].dial.is_none());
    }
    drop((x, y));
    fs::remove_dir_all(a.root).unwrap();
    fs::remove_dir_all(b.root).unwrap();
}
use super::invitations::wait;
use crate::link::{Resume, Unfinished};

fn reports(events: &Receiver<Tell>) -> Vec<(Option<u64>, Vec<Unfinished>)> {
    events
        .try_iter()
        .filter_map(|e| match e {
            Tell::Unfinished(reply, rows) => Some((reply, rows)),
            _ => None,
        })
        .collect()
}

fn retry_action(rx: &Receiver<Tell>) -> u64 {
    let (_, list) = reports(rx).pop().unwrap();
    assert_eq!(list.len(), 1);
    let Resume::Ready(action) = list[0].state else {
        panic!("missing retry")
    };
    action
}

fn start_retry(w: &mut Worker<'_>, rx: &Receiver<Tell>, action: u64) {
    w.command(Ask::ResumePairing(action));
    let replies = reports(rx);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].0, Some(action));
    assert_eq!(replies[0].1[0].state, Resume::Trying);
}

fn connected(x: &mut Worker<'_>, y: &mut Worker<'_>) {
    wait(|| {
        x.poll();
        y.poll();
        x.talks[0].session.is_some() && y.talks[0].session.is_some()
    });
}

fn recover(accepted_listener: Option<bool>) {
    let (a, mut left, rx) = Profiles::new();
    let (b, mut right, ry) = Profiles::new();
    left.friends.clear();
    right.friends.clear();
    let mut x = a.open(Some(left));
    let mut y = b.open(Some(right));
    interrupted(&mut x, &mut y);
    let id = ChatId(0);
    let route = x.profile.friend(id).route.clone();
    let peers = [x.profile.friend(id).peer, y.profile.friend(id).peer];
    let x_listens = x.profile.identity.public_key() < y.profile.identity.public_key();
    if let Some(listener) = accepted_listener {
        let w = if x_listens == listener {
            &mut x
        } else {
            &mut y
        };
        w.profile.activate(id, None).unwrap();
    }
    drop((x, y));
    let mut x = a.open(None);
    let mut y = b.open(None);
    y.root = &a.root;
    for (w, events) in [(&mut x, &rx), (&mut y, &ry)] {
        w.command(Ask::GoOnline);
        if w.profile.friend(id).bond.is_none() {
            let action = retry_action(events);
            w.command(send(7, "not a friend yet"));
            w.command(Ask::Compare(id));
            w.command(Ask::Reconnect(id));
            assert!(events.try_recv().is_err());
            assert!(
                w.profile
                    .history
                    .ordered_page(w.profile.friend(id).peer, None)
                    .unwrap()
                    .rows
                    .is_empty()
            );
            start_retry(w, events, action);
            w.command(Ask::ResumePairing(action));
            let replies = reports(events);
            assert_eq!(replies.len(), 1);
            assert_eq!(replies[0].0, Some(action));
            assert_eq!(replies[0].1[0].state, Resume::Trying);
        } else {
            assert!(reports(events).iter().all(|(_, rows)| rows.is_empty()));
        }
    }
    connected(&mut x, &mut y);
    for (i, (w, events)) in [(&x, &rx), (&y, &ry)].into_iter().enumerate() {
        let f = w.profile.friend(id);
        assert!(f.route == route && f.peer == peers[i]);
        assert!(!f.verified);
        assert_eq!(f.bond, Some(Bond::Friend));
        if accepted_listener != Some(x_listens == (i == 0)) {
            assert!(reports(events).last().unwrap().1.is_empty());
        }
    }
    x.command(send(9, "after the retry"));
    wait(|| {
        x.poll();
        y.poll();
        x.talks[0].sending.is_none() && x.talks[0].queued.is_empty()
    });
    let text = x.profile.history.ordered_page(peers[0], None).unwrap();
    assert_eq!(text.rows.len(), 1);
    assert!(text.rows[0].1.as_ref().unwrap().confirmation.is_some());
    x.command(Ask::GoOffline);
    y.command(Ask::GoOffline);
    drop((x, y));
    let mut x = a.open(None);
    let mut y = b.open(None);
    y.root = &a.root;
    for w in [&mut x, &mut y] {
        assert_eq!(w.profile.friend(id).bond, Some(Bond::Friend));
        assert_eq!(
            w.profile
                .history
                .ordered_page(w.profile.friend(id).peer, None)
                .unwrap()
                .rows
                .len(),
            1
        );
        w.command(Ask::GoOnline);
    }
    connected(&mut x, &mut y);
    drop((x, y));
    fs::remove_dir_all(a.root).unwrap();
    fs::remove_dir_all(b.root).unwrap();
}

#[test]
fn two_partial_saves_need_both_clicks_then_reconnect_automatically() {
    recover(None);
}

#[test]
fn one_unfinished_save_can_meet_an_accepted_friend_in_either_role() {
    recover(Some(true));
    recover(Some(false));
}

#[test]
fn going_offline_invalidates_a_retry_before_a_late_peer_reopens() {
    let (a, mut left, rx) = Profiles::new();
    let (b, mut right, ry) = Profiles::new();
    left.friends.clear();
    right.friends.clear();
    let mut x = a.open(Some(left));
    let mut y = b.open(Some(right));
    interrupted(&mut x, &mut y);
    drop((x, y));
    let mut x = a.open(None);
    let mut y = b.open(None);
    y.root = &a.root;
    x.command(Ask::GoOnline);
    let first = retry_action(&rx);
    start_retry(&mut x, &rx, first);
    x.poll();
    x.command(Ask::GoOffline);
    assert!(x.talks[0].listener.is_none() && x.talks[0].dial.is_none());
    let second = retry_action(&rx);
    assert_ne!(first, second);
    x.command(Ask::ResumePairing(first));
    assert_eq!(reports(&rx)[0].0, Some(first));
    x.command(Ask::GoOnline);
    y.command(Ask::GoOnline);
    let current = retry_action(&rx);
    let remote = retry_action(&ry);
    start_retry(&mut y, &ry, remote);
    x.command(Ask::ResumePairing(first));
    let reports = reports(&rx);
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].0, Some(first));
    assert_eq!(reports[0].1[0].state, Resume::Ready(current));
    for _ in 0..5 {
        x.poll();
        y.poll();
    }
    assert!(x.talks[0].listener.is_none() && x.talks[0].dial.is_none());
    assert!(x.profile.friend(ChatId(0)).bond.is_none());
    start_retry(&mut x, &rx, current);
    connected(&mut x, &mut y);
    drop((x, y));
    fs::remove_dir_all(a.root).unwrap();
    fs::remove_dir_all(b.root).unwrap();
}

#[test]
fn an_unavailable_offer_location_preserves_the_pending_profile() {
    let (a, mut left, rx) = Profiles::new();
    let (b, mut right, ry) = Profiles::new();
    left.friends.clear();
    right.friends.clear();
    let mut x = a.open(Some(left));
    let mut y = b.open(Some(right));
    interrupted(&mut x, &mut y);
    drop((x, y));
    let missing = a.root.join("missing");
    let mut x = a.open(None);
    let mut y = b.open(None);
    let (listener, events) = if x.profile.identity.public_key() < y.profile.identity.public_key() {
        (&mut x, rx)
    } else {
        (&mut y, ry)
    };
    listener.root = &missing;
    listener.command(Ask::GoOnline);
    let first = retry_action(&events);
    start_retry(listener, &events, first);
    listener.poll();
    let (_, list) = reports(&events).pop().unwrap();
    let Resume::Unavailable(second) = list[0].state else {
        panic!("expected a storage problem")
    };
    assert_ne!(first, second);
    listener.root = &a.root;
    listener.command(Ask::ResumePairing(first));
    listener.poll();
    assert!(listener.talks[0].listener.is_none());
    let _ = reports(&events);
    start_retry(listener, &events, second);
    listener.poll();
    assert!(listener.talks[0].listener.is_some());
    listener.command(Ask::GoOffline);
    drop((x, y));
    let x = a.open(None);
    let y = b.open(None);
    for w in [&x, &y] {
        assert_eq!(w.profile.friend(ChatId(0)).bond, None);
    }
    drop((x, y));
    fs::remove_dir_all(a.root).unwrap();
    fs::remove_dir_all(b.root).unwrap();
}

#[test]
fn an_action_refused_while_offline_cannot_later_start_a_retry() {
    let (a, mut left, rx) = Profiles::new();
    let (b, mut right, _) = Profiles::new();
    left.friends.clear();
    right.friends.clear();
    let mut x = a.open(Some(left));
    let mut y = b.open(Some(right));
    interrupted(&mut x, &mut y);
    drop((x, y));
    let mut x = a.open(None);
    x.command(Ask::GoOffline);
    let old = retry_action(&rx);
    x.command(Ask::ResumePairing(old));
    let refused = reports(&rx);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].0, Some(old));
    x.command(Ask::GoOnline);
    let offered = retry_action(&rx);
    x.command(Ask::ResumePairing(old));
    let replay = reports(&rx);
    assert_eq!(replay[0].1[0].state, Resume::Ready(offered));
    assert_ne!(old, offered);
    drop(x);
    fs::remove_dir_all(a.root).unwrap();
    fs::remove_dir_all(b.root).unwrap();
}

#[test]
fn saving_a_contact_before_readiness_does_not_flash_a_retry() {
    let (a, mut left, rx) = Profiles::new();
    let (b, mut right, _ry) = Profiles::new();
    left.friends.clear();
    right.friends.clear();
    let mut x = a.open(Some(left));
    let mut y = b.open(Some(right));
    x.online = true;
    y.online = true;
    y.command(Ask::Invite);
    let ticket = Ticket(4);
    x.command(Ask::Join {
        ticket,
        code: y.offer.as_mut().unwrap().code().unwrap(),
    });
    wait(|| {
        x.poll();
        y.poll();
        x.joining.as_ref().is_some_and(|(_, d)| d.asked())
            && !y.offer.as_ref().unwrap().requests().is_empty()
    });
    let request = y.offer.as_ref().unwrap().requests()[0].id;
    y.command(Ask::Answer {
        request,
        accept: true,
    });
    wait(|| {
        x.poll();
        !x.profile.friends().is_empty()
    });
    x.command(Ask::ResumePairing(0));
    let updates = reports(&rx);
    assert_eq!(updates.last().unwrap().0, Some(0));
    assert!(updates.iter().all(|(_, rows)| rows.is_empty()));
    x.command(Ask::StopJoining { ticket });
    let mut row = false;
    let mut pending = false;
    for event in rx.try_iter() {
        match event {
            Tell::Unfinished(None, list) => {
                row = list.len() == 1 && matches!(list[0].state, Resume::Ready(_))
            }
            Tell::Joined { ticket: t, result } if t == ticket => {
                assert!(row);
                assert_eq!(result, Err(crate::link::CodeProblem::Pending));
                pending = true;
            }
            _ => (),
        }
    }
    assert!(pending);
    drop((x, y));
    fs::remove_dir_all(a.root).unwrap();
    fs::remove_dir_all(b.root).unwrap();
}

fn saved_profiles(
    accepted: bool,
    check: impl FnOnce(&mut Worker<'_>, &mut Worker<'_>, &Receiver<Tell>, &Receiver<Tell>),
) {
    let (a, mut left, rx) = Profiles::new();
    let (b, mut right, ry) = Profiles::new();
    left.friends.clear();
    right.friends.clear();
    let mut x = a.open(Some(left));
    let mut y = b.open(Some(right));
    interrupted(&mut x, &mut y);
    if accepted {
        x.profile.activate(ChatId(0), None).unwrap();
        y.profile.activate(ChatId(0), None).unwrap();
    }
    drop((x, y));
    let mut x = a.open(None);
    let mut y = b.open(None);
    y.root = &a.root;
    for (w, events) in [(&mut x, &rx), (&mut y, &ry)] {
        w.command(Ask::GoOnline);
        if !accepted {
            let number = retry_action(events);
            start_retry(w, events, number);
        }
    }
    if x.profile.identity.public_key() < y.profile.identity.public_key() {
        check(&mut x, &mut y, &rx, &ry);
    } else {
        check(&mut y, &mut x, &ry, &rx);
    }
    drop((x, y));
    fs::remove_dir_all(a.root).unwrap();
    fs::remove_dir_all(b.root).unwrap();
}

#[test]
fn an_unrelated_request_does_not_consume_a_reconnect_listener() {
    use damson_transport::pairing::Code;
    for accepted in [false, true] {
        saved_profiles(accepted, |listener, dialer, _, _| {
            listener.poll();
            let code = listener.talks[0].listener.as_mut().unwrap().code().unwrap();
            let other = super::super::capacity::identity();
            let mut opening = Code::parse(&code)
                .unwrap()
                .begin_request(&other, until())
                .unwrap();
            wait(|| {
                listener.poll();
                opening.poll().is_some_and(|r| r.is_err())
            });
            assert!(
                listener.talks[0]
                    .listener
                    .as_mut()
                    .is_some_and(|o| o.code().unwrap() == code),
                "a different key retired the listener"
            );
            connected(listener, dialer);
        });
    }
}

#[test]
fn a_stale_offer_after_a_crash_allows_the_same_retry_to_find_a_new_one() {
    saved_profiles(false, |listener, dialer, _, events| {
        let old = crate::runtime::Offer::publish(
            listener.root,
            &listener.profile.identity,
            listener.profile.friend(ChatId(0)),
        )
        .unwrap();
        let file = fs::read_dir(listener.root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "offer"))
            .unwrap();
        // Keep the protected file after the original socket has closed.
        let saved = listener.root.join("stale");
        fs::rename(&file, &saved).unwrap();
        drop(old);
        fs::rename(&saved, &file).unwrap();
        dialer.poll();
        assert!(dialer.talks[0].dial.is_some());
        wait(|| {
            dialer.poll();
            dialer.talks[0].dial.is_none()
        });
        assert!(reports(events).is_empty(), "a closed port ended the retry");
        connected(listener, dialer);
    });
}

#[test]
fn a_revoked_friend_cannot_install_a_completed_reconnect() {
    use crate::link::Management;
    for block in [false, true] {
        saved_profiles(true, |listener, dialer, _, _| {
            wait(|| {
                listener.poll();
                dialer.poll();
                listener.talks[0].resuming.is_some()
            });
            wait(|| {
                dialer.poll();
                dialer.talks[0].session.is_some()
            });
            listener.command(Ask::Manage {
                chat: ChatId(0),
                ticket: Ticket(1),
                change: if block {
                    Management::Block
                } else {
                    Management::Remove
                },
            });
            listener.poll();
            assert!(listener.talks[0].session.is_none() && listener.talks[0].resuming.is_none());
            assert_eq!(
                listener.profile.friend(ChatId(0)).bond,
                Some(if block { Bond::Blocked } else { Bond::Removed })
            );
        });
    }
}

#[test]
fn the_search_limit_cannot_discard_a_completed_exchange() {
    saved_profiles(false, |listener, dialer, events, _| {
        wait(|| {
            listener.poll();
            dialer.poll();
            listener.talks[0].resuming.is_some()
        });
        wait(|| {
            dialer.poll();
            dialer.talks[0].session.is_some()
        });
        let after = Instant::now() + Duration::from_secs(60);
        wait(|| {
            listener.reconnect(0, after);
            listener.talks[0].session.is_some()
        });
        assert_eq!(listener.profile.friend(ChatId(0)).bond, Some(Bond::Friend));
        assert!(reports(events).last().unwrap().1.is_empty());
    });
}

#[test]
fn a_search_expires_once_and_needs_a_fresh_action() {
    saved_profiles(false, |listener, dialer, rx, ry| {
        let expire = |w: &mut Worker<'_>, events: &Receiver<Tell>| {
            w.poll();
            w.reconnect(0, Instant::now() + Duration::from_secs(60));
            let all = reports(events);
            assert_eq!(all.len(), 1);
            let Resume::Failed(action) = all[0].1[0].state else {
                panic!("no retry after timeout")
            };
            w.poll();
            assert!(w.talks[0].listener.is_none() && w.talks[0].dial.is_none());
            assert!(reports(events).is_empty());
            start_retry(w, events, action);
        };
        expire(dialer, ry);
        expire(listener, rx);
    });
}

#[test]
fn a_dismissed_pairing_is_forgotten_and_can_start_again() {
    use crate::runtime::{network, routing::record};
    let (a, mut left, rx) = Profiles::new();
    let (b, mut right, _ry) = Profiles::new();
    left.friends.clear();
    right.friends.clear();
    let mut x = a.open(Some(left));
    let mut y = b.open(Some(right));
    let (one, two) = pair(&x.profile.identity, &y.profile.identity);
    record::Prepared::begin(&x.profile, &one, network::now() as u64)
        .unwrap()
        .keep();
    x.profile.stage(&one).unwrap();
    y.profile.stage(&two).unwrap();
    let records = |w: &Worker<'_>| {
        let entries = fs::read_dir(w.profile.directory()).unwrap();
        entries
            .filter(|e| {
                let name = e.as_ref().unwrap().file_name();
                name.to_string_lossy().starts_with("route-")
            })
            .count()
    };
    assert_eq!(records(&x), 1);
    drop((x, y));
    let mut x = a.open(None);
    let mut y = b.open(None);
    y.root = &a.root;
    let row = |rx: &Receiver<Tell>| {
        let (_, mut rows) = reports(rx).pop().unwrap();
        assert_eq!(rows.len(), 1);
        rows.remove(0)
    };
    x.command(Ask::GoOnline);
    let first = row(&rx);
    let Resume::Ready(action) = first.state else {
        panic!("missing retry")
    };

    // A running attempt and an unknown row change nothing.
    start_retry(&mut x, &rx, action);
    x.command(Ask::DismissPairing(first.id));
    x.command(Ask::DismissPairing(first.id + 1_000));
    assert!(reports(&rx).is_empty());
    assert!(x.profile.friend(ChatId(0)).can_connect() && records(&x) == 1);
    x.command(Ask::GoOffline);
    let ended = row(&rx);
    assert_eq!(ended.id, first.id);

    // Dismissal works offline and only once.
    x.command(Ask::DismissPairing(first.id));
    assert_eq!(reports(&rx).pop().unwrap(), (None, Vec::new()));
    assert_eq!(records(&x), 0);
    x.command(Ask::DismissPairing(first.id));
    let Resume::Ready(old) = ended.state else {
        panic!("missing retry")
    };
    x.command(Ask::GoOnline);
    x.command(Ask::ResumePairing(old));
    for _ in 0..5 {
        x.poll();
    }
    assert!(reports(&rx).iter().all(|(_, rows)| rows.is_empty()));
    let idle = &x.talks[0];
    assert!(idle.listener.is_none() && idle.dial.is_none() && idle.resuming.is_none());
    drop(x);
    let mut x = a.open(None);
    assert!(x.profile.friends().is_empty());
    assert!(reports(&rx).iter().all(|(_, rows)| rows.is_empty()));

    // The same person can pair again, although the other side still has the old attempt.
    let (contact, other) = pair(&x.profile.identity, &y.profile.identity);
    let id = x.profile.stage(&contact).unwrap().0;
    assert_eq!(id, ChatId(0));
    assert_eq!(y.profile.stage(&other).unwrap().0, ChatId(0));
    assert!(x.profile.friend(id).route == y.profile.friend(id).route);
    drop((x, y));
    fs::remove_dir_all(a.root).unwrap();
    fs::remove_dir_all(b.root).unwrap();
}
