use super::*;
use crate::tests::{profile, streams};
use std::io::{Read, Write};

const PAIR: [RelayRoute; 2] = [
    RelayRoute {
        number: 7,
        endpoint: [1; 32],
    },
    RelayRoute {
        number: 19,
        endpoint: [2; 32],
    },
];

struct TestStream(TcpStream, RelayRoute);

impl RelayStream for TestStream {
    fn route(&self) -> RelayRoute {
        self.1
    }
    fn read_until(&mut self, data: &mut [u8], deadline: Instant) -> io::Result<usize> {
        self.0.set_read_timeout(Some(
            deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(timeout)?,
        ))?;
        self.0.read(data)
    }
    fn write_until(&mut self, data: &[u8], deadline: Instant) -> io::Result<usize> {
        self.0.set_write_timeout(Some(
            deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(timeout)?,
        ))?;
        self.0.write(data)
    }
    fn readable(&mut self, until: Option<Instant>) -> io::Result<bool> {
        if let Some(deadline) = until {
            self.0.set_read_timeout(Some(
                deadline
                    .checked_duration_since(Instant::now())
                    .ok_or_else(timeout)?,
            ))?;
        } else {
            self.0.set_nonblocking(true)?;
        }
        let result = self.0.peek(&mut [0]);
        self.0.set_nonblocking(false)?;
        match result {
            Ok(_) => Ok(true),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }
    fn interrupt(&self) -> Box<dyn FnOnce() + Send> {
        let stream = self.0.try_clone().unwrap();
        Box::new(move || {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        })
    }
}

fn ready(invite: &mut Invitation, opening: &mut Opening, until: Instant) -> io::Result<Waiting> {
    let mut id = None;
    let mut waiting = None;
    loop {
        if id.is_none() {
            id = invite.poll_receive().transpose()?;
        }
        if waiting.is_none() {
            waiting = opening.poll().transpose()?;
        }
        if let (Some(id), Some(wait)) = (id, &waiting) {
            assert!(id == wait.id());
            return Ok(waiting.unwrap());
        }
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn send(
    invite: &mut Invitation,
    identity: &Identity,
    index: usize,
    until: Instant,
) -> io::Result<Waiting> {
    let code = RelayCode::parse(&invite.code()?, |pair| pair == PAIR)?;
    let (incoming, outgoing) = streams()?;
    invite.begin_relay_receive(TestStream(incoming, PAIR[index]), until)?;
    let mut opening = code.begin_request(identity, TestStream(outgoing, PAIR[index]), until)?;
    ready(invite, &mut opening, until)
}

#[test]
fn an_interrupt_is_bound_to_one_pending_relay_request() -> io::Result<()> {
    let until = Instant::now() + REQUEST_TIMEOUT;
    let mut invite = Invitation::create_relayed(&profile("North"), PAIR)?;
    let first = send(&mut invite, &profile("South"), 0, until)?;
    let other = send(&mut invite, &profile("West"), 1, until)?;
    let id = first.id();
    let stop = invite.interrupter(id)?;
    let limit = Instant::now() + Duration::from_secs(2);
    assert!(limit < until);
    stop();
    let error = first.decision(until).err().expect("interrupted request");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
    while invite.pending().contains(&id) {
        assert!(Instant::now() < limit);
        std::thread::yield_now();
    }
    assert!(Instant::now() < limit);
    assert!(invite.interrupter(id).is_err());
    invite.decline(other.id(), until)?;
    assert!(other.decision(until)?.is_none());
    Ok(())
}

#[test]
fn retry_retires_only_the_previous_request_from_that_key() -> io::Result<()> {
    let until = Instant::now() + REQUEST_TIMEOUT;
    let mut invite = Invitation::create_relayed(&profile("North"), PAIR)?;
    let person = profile("West");
    let old = send(&mut invite, &person, 0, until)?;
    let stop = invite.interrupter(old.id())?;
    let other = send(&mut invite, &profile("West"), 1, until)?;
    let new = send(&mut invite, &person, 1, until)?;
    stop();
    assert!(invite.interrupter(old.id()).is_err());
    assert!(old.id() != new.id());
    assert!(invite.approve_pending(old.id(), until)?.is_none());
    assert!(invite.pending().len() == 2);
    assert!(invite.pending().contains(&new.id()));
    assert!(invite.pending().contains(&other.id()));
    assert!(old.decision(until).is_err());
    invite.decline(new.id(), until)?;
    assert!(new.decision(until)?.is_none());
    invite.decline(other.id(), until)?;
    assert!(other.decision(until)?.is_none());
    Ok(())
}

#[test]
fn a_delayed_first_attempt_cannot_supersede_a_later_decision() -> io::Result<()> {
    let until = Instant::now() + REQUEST_TIMEOUT;
    let mut invite = Invitation::create_relayed(&profile("North"), PAIR)?;
    let person = profile("South");
    let (blocked, slow) = streams()?;
    let code = RelayCode::parse(&invite.code()?, |pair| pair == PAIR)?;
    invite.begin_relay_receive(TestStream(blocked, PAIR[0]), until)?;
    let new = send(&mut invite, &person, 1, until)?;
    invite.decline(new.id(), until)?;
    assert!(new.decision(until)?.is_none());
    let mut opening = code.begin_request(&person, TestStream(slow, PAIR[0]), until)?;
    assert!(ready(&mut invite, &mut opening, until).is_err());
    assert!(invite.pending().is_empty());
    assert_eq!(invite.0.as_ref().unwrap().remaining, MAX_ATTEMPTS - 2);
    Ok(())
}

#[test]
fn malformed_or_unapproved_routes_never_become_local_codes() -> io::Result<()> {
    let identity = profile("North");
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let mut local = Invitation::create(&identity, &listener)?;
    let mut relayed = Invitation::create_relayed(&identity, PAIR)?;
    let code = relayed.code()?;
    assert!(code.starts_with("08"));
    assert!(RelayCode::parse(&format!("06{}", &code[2..]), |_| true).is_err());
    assert!(RelayCode::parse(&format!("04{}", &code[2..]), |_| true).is_err());
    assert_eq!(code.len(), 2 * RELAY_SIZE);
    assert_eq!(code.len(), MAX_CODE_BYTES);
    assert!(Code::parse(&code).is_err());
    assert!(RelayCode::parse(&local.code()?, |_| true).is_err());
    assert!(RelayCode::parse(&code, |_| false).is_err());
    let RelayCode(Code(bytes)) = RelayCode::parse(&code, |_| true)?;
    for index in [0, 1, 2] {
        let mut bad = bytes.clone();
        bad[index] = 0;
        assert!(RelayCode::parse(&hex(&bad), |_| true).is_err());
    }
    for bad in [
        format!("{code}0"),
        format!("{code}00"),
        code[2..].to_owned(),
        format!("0X{}", &code[2..]),
    ] {
        assert!(RelayCode::parse(&bad, |_| true).is_err());
    }
    for route in [
        RelayRoute {
            number: PAIR[0].number,
            ..PAIR[1]
        },
        RelayRoute {
            endpoint: PAIR[0].endpoint,
            ..PAIR[1]
        },
        RelayRoute {
            endpoint: [0; 32],
            ..PAIR[1]
        },
    ] {
        assert!(Invitation::create_relayed(&identity, [PAIR[0], route]).is_err());
    }
    let (a, b) = streams()?;
    let until = Instant::now() + REQUEST_TIMEOUT;
    assert!(
        local
            .begin_relay_receive(TestStream(a, PAIR[0]), until)
            .is_err()
    );
    assert!(relayed.begin_receive(b, until).is_err());
    let (a, b) = streams()?;
    let stale = RelayRoute {
        number: PAIR[0].number,
        endpoint: [9; 32],
    };
    assert!(
        relayed
            .begin_relay_receive(TestStream(a, stale), until)
            .is_err()
    );
    assert!(
        RelayCode::parse(&code, |r| r == PAIR)?
            .begin_request(&identity, TestStream(b, stale), until)
            .is_err()
    );
    Ok(())
}

#[test]
fn a_changed_backup_is_refused_even_on_the_original_primary() -> io::Result<()> {
    let mut owner = Invitation::create_relayed(&profile("North"), PAIR)?;
    let RelayCode(Code(mut raw)) = RelayCode::parse(&owner.code()?, |_| true)?;
    raw[RELAY_SIZE - 1] ^= 1;
    let code = RelayCode::parse(&hex(&raw), |_| true)?;
    let until = Instant::now() + REQUEST_TIMEOUT;
    let (a, b) = streams()?;
    owner.begin_relay_receive(TestStream(a, PAIR[0]), until)?;
    let mut request = code.begin_request(&profile("South"), TestStream(b, PAIR[0]), until)?;
    assert!(ready(&mut owner, &mut request, until).is_err());
    assert!(owner.pending().is_empty());
    assert_eq!(owner.0.as_ref().unwrap().remaining, MAX_ATTEMPTS);
    Ok(())
}

#[test]
fn each_route_has_one_slot_and_both_expire_together() -> io::Result<()> {
    let mut owner = Invitation::create_relayed(&profile("North"), PAIR)?;
    let until = Instant::now() + REQUEST_TIMEOUT;
    let mut clients = Vec::new();
    for route in PAIR {
        let (a, b) = streams()?;
        clients.push(b);
        owner.begin_relay_receive(TestStream(a, route), until)?;
        let (extra, _peer) = streams()?;
        assert_eq!(
            owner
                .begin_relay_receive(TestStream(extra, route), until)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
    }
    owner.0.as_mut().unwrap().expires.left = Duration::ZERO;
    assert!(!owner.is_active());
    for mut client in clients {
        client.set_read_timeout(Some(Duration::from_secs(1)))?;
        assert_eq!(client.read(&mut [0])?, 0);
    }
    assert!(owner.code().is_err());
    Ok(())
}

#[test]
fn a_full_list_still_allows_the_same_person_to_replace_their_own_request() -> io::Result<()> {
    let mut owner = Invitation::create_relayed(&profile("North"), PAIR)?;
    let user = profile("South");
    let until = Instant::now() + Duration::from_secs(12);
    let stale = send(&mut owner, &user, 0, until)?;
    let mut waiting = Vec::new();
    for _ in 1..MAX_PENDING {
        waiting.push(send(&mut owner, &profile("Other"), 1, until)?);
    }
    assert!(send(&mut owner, &profile("Stranger"), 1, until).is_err());
    let next = send(&mut owner, &user, 1, until)?;
    assert_eq!(owner.pending().len(), MAX_PENDING);
    assert!(owner.approve_pending(stale.id(), until)?.is_none());
    assert!(owner.pending().contains(&next.id()));
    assert!(waiting.iter().all(|w| owner.pending().contains(&w.id())));
    owner.revoke();
    assert!(next.decision(until).is_err());
    Ok(())
}

#[test]
fn losing_the_relay_after_readiness_preserves_contact_approval() -> io::Result<()> {
    let mut owner = Invitation::create_relayed(&profile("North"), PAIR)?;
    let until = Instant::now() + REQUEST_TIMEOUT;
    let selected = send(&mut owner, &profile("South"), 1, until)?;
    let id = selected.id();
    std::thread::scope(|scope| -> io::Result<()> {
        let join = scope.spawn(move || -> io::Result<()> {
            let contact = selected.decision(until)?.ok_or_else(refused)?;
            let session = contact.start_routed::<TestStream>(PeerId(1), until, |_| {
                Err(io::ErrorKind::ConnectionReset.into())
            })?;
            assert!(session.is_none());
            Ok(())
        });
        let contact = owner.approve(id, until)?;
        let session = contact.start_routed::<TestStream>(PeerId(2), until, |_| Ok(None))?;
        assert!(session.is_none());
        join.join().unwrap()
    })
}

#[test]
fn only_the_approved_route_can_start_a_chat() -> io::Result<()> {
    let mut owner = Invitation::create_relayed(&profile("North"), PAIR)?;
    let until = Instant::now() + REQUEST_TIMEOUT;
    let other = send(&mut owner, &profile("West"), 0, until)?;
    let guest = profile("South");
    let selected = send(&mut owner, &guest, 1, until)?;
    let id = selected.id();
    let (a, mut b) = streams()?;
    owner.begin_relay_receive(TestStream(a, PAIR[0]), until)?;
    std::thread::scope(|scope| -> io::Result<()> {
        let join = scope.spawn(move || -> io::Result<()> {
            let contact = selected.decision(until)?.ok_or_else(refused)?;
            assert_eq!(contact.name(), "North");
            assert_eq!(contact.start_chat(PeerId(1), until)?.finish().count(), 0);
            Ok(())
        });
        let contact = owner.approve(id, until)?;
        assert!(contact.public_key() == guest.public_key());
        assert!(!owner.is_active());
        assert!(owner.approve_pending(other.id(), until)?.is_none());
        assert!(other.decision(until).is_err());
        b.set_read_timeout(Some(Duration::from_secs(1)))?;
        assert_eq!(b.read(&mut [0])?, 0);
        assert_eq!(contact.start_chat(PeerId(2), until)?.finish().count(), 0);
        join.join().unwrap()
    })
}

fn saved<'a>(peer: u128, friend: &'a Identity, secret: &'a [u8; 32]) -> crate::SavedPeer<'a> {
    crate::SavedPeer {
        peer: PeerId(peer),
        public_key: friend.public_key(),
        rendezvous: secret,
    }
}

#[test]
fn reconnect_checks_the_selected_destination_before_writing() -> io::Result<()> {
    let north = profile("North");
    let south = profile("South");
    let mut secret = [0; 32];
    rand::fill(&mut secret).unwrap();
    let until = Instant::now() + REQUEST_TIMEOUT;
    let unlisted = RelayRoute {
        number: 0,
        ..PAIR[0]
    };
    let empty = RelayRoute {
        endpoint: [0; 32],
        ..PAIR[0]
    };
    for (actual, selected) in [
        (PAIR[0], PAIR[1]),
        (PAIR[1], PAIR[0]),
        (unlisted, unlisted),
        (empty, empty),
    ] {
        let (client, mut other) = streams()?;
        other.set_read_timeout(Some(Duration::from_secs(1)))?;
        let result = Session::reconnect_relayed(
            TestStream(client, actual),
            selected,
            Role::Client,
            &north,
            saved(1, &south, &secret),
            until,
        );
        assert_eq!(
            result.err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(other.read(&mut [0])?, 0);
    }
    Ok(())
}

#[test]
fn relay_reconnect_requires_the_saved_profile_and_secret_on_each_route() -> io::Result<()> {
    let north = profile("North");
    let south = profile("South");
    let namesake = profile("South");
    let mut shared = [0; 32];
    let mut unrelated = [0; 32];
    rand::fill(&mut shared).unwrap();
    rand::fill(&mut unrelated).unwrap();
    let until = Instant::now() + REQUEST_TIMEOUT;
    for route in PAIR {
        for (person, secret, allowed) in [
            (&south, &shared, true),
            (&namesake, &shared, false),
            (&south, &unrelated, false),
        ] {
            let (left, right) = streams()?;
            std::thread::scope(|scope| -> io::Result<()> {
                let job = scope.spawn(|| {
                    Session::reconnect_relayed(
                        TestStream(right, route),
                        route,
                        Role::Client,
                        person,
                        saved(2, &north, secret),
                        until,
                    )
                });
                let server = Session::reconnect_relayed(
                    TestStream(left, route),
                    route,
                    Role::Server,
                    &north,
                    saved(1, &south, &shared),
                    until,
                );
                let client = job.join().unwrap();
                if allowed {
                    let (server, client) = (server?, client?);
                    assert!(server.pending.peer == PeerId(1) && client.pending.peer == PeerId(2));
                    assert_eq!(server.finish().count(), 0);
                    assert_eq!(client.finish().count(), 0);
                } else {
                    assert!(server.is_err() && client.is_err());
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}

#[test]
fn the_listener_offer_is_specific_to_one_reconnect() -> io::Result<()> {
    let listener = profile("North");
    let caller = profile("South");
    let mut secret = [0; 32];
    rand::fill(&mut secret).unwrap();
    let until = Instant::now() + REQUEST_TIMEOUT;
    let route = PAIR[0];
    let mut old = [0; 60];
    let (a, mut b) = streams()?;
    b.set_read_timeout(Some(Duration::from_secs(2)))?;
    std::thread::scope(|scope| -> io::Result<()> {
        let job = scope.spawn(|| {
            Session::reconnect_relayed(
                TestStream(a, route),
                route,
                Role::Server,
                &listener,
                saved(1, &caller, &secret),
                until,
            )
        });
        b.write_all(&[1; 32])?;
        b.read_exact(&mut old)?;
        drop(b);
        assert!(job.join().unwrap().is_err());
        Ok(())
    })?;
    let mut previous = [1; 32];
    for _ in 0..2 {
        let (a, mut b) = streams()?;
        b.set_read_timeout(Some(Duration::from_secs(2)))?;
        std::thread::scope(|scope| -> io::Result<()> {
            let job = scope.spawn(|| {
                Session::reconnect_relayed(
                    TestStream(a, route),
                    route,
                    Role::Client,
                    &caller,
                    saved(2, &listener, &secret),
                    until,
                )
            });
            let mut fresh = [0; 32];
            b.read_exact(&mut fresh)?;
            assert!(fresh != previous);
            previous = fresh;
            b.write_all(&old)?;
            b.shutdown(std::net::Shutdown::Write)?;
            // The rejected offer ends the exchange before a TLS client hello.
            assert_eq!(b.read(&mut [0])?, 0);
            assert_eq!(
                job.join().unwrap().err().unwrap().kind(),
                io::ErrorKind::PermissionDenied
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn reconnect_bounds_the_first_operation_in_either_role() -> io::Result<()> {
    struct Observe(std::sync::mpsc::SyncSender<Instant>);
    impl RelayStream for Observe {
        fn route(&self) -> RelayRoute {
            PAIR[0]
        }
        fn interrupt(&self) -> Box<dyn FnOnce() + Send> {
            Box::new(|| {})
        }
        fn readable(&mut self, _: Option<Instant>) -> io::Result<bool> {
            unreachable!()
        }
        fn read_until(&mut self, _: &mut [u8], deadline: Instant) -> io::Result<usize> {
            self.0.try_send(deadline).unwrap();
            Err(timeout())
        }
        fn write_until(&mut self, _: &[u8], deadline: Instant) -> io::Result<usize> {
            self.0.try_send(deadline).unwrap();
            Err(timeout())
        }
    }

    let north = profile("North");
    let south = profile("South");
    let mut secret = [0; 32];
    rand::fill(&mut secret).unwrap();
    for role in [Role::Client, Role::Server] {
        for seconds in [2, 60] {
            let (send, recv) = std::sync::mpsc::sync_channel(1);
            let start = Instant::now();
            let limit = start + Duration::from_secs(seconds);
            let result = Session::reconnect_relayed(
                Observe(send),
                PAIR[0],
                role,
                &north,
                saved(1, &south, &secret),
                limit,
            );
            assert_eq!(result.err().unwrap().kind(), io::ErrorKind::TimedOut);
            let observed = recv.try_recv().unwrap();
            let bound = Duration::from_secs(5);
            assert!(
                (limit.min(start + bound)..=limit.min(Instant::now() + bound)).contains(&observed)
            );
        }
    }
    Ok(())
}

#[test]
fn an_expired_receipt_interrupts_the_relay_and_keeps_the_message_pending() -> io::Result<()> {
    let north = profile("North");
    let south = profile("South");
    let mut secret = [0; 32];
    rand::fill(&mut secret).unwrap();
    let route = PAIR[0];
    for poll in [true, false] {
        let until = Instant::now() + REQUEST_TIMEOUT;
        let (left, right) = streams()?;
        // A second handle distinguishes explicit shutdown from simply dropping the link.
        let witness = left.try_clone()?;
        let mut observer = right.try_clone()?;
        std::thread::scope(|scope| -> io::Result<()> {
            let job = scope.spawn(|| {
                Session::reconnect_relayed(
                    TestStream(right, route),
                    route,
                    Role::Client,
                    &south,
                    saved(2, &north, &secret),
                    until,
                )
            });
            let mut server = Session::reconnect_relayed(
                TestStream(left, route),
                route,
                Role::Server,
                &north,
                saved(1, &south, &secret),
                until,
            )?;
            let client = job.join().unwrap()?;
            observer.set_read_timeout(Some(Duration::from_millis(300)))?;
            let key = server
                .pending
                .start(41, "pending", Instant::now(), |_, _| Ok::<_, ()>(true))
                .unwrap();
            let result = if poll {
                server.readable_now()
            } else {
                server.wait_readable(until)
            };
            assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::TimedOut));
            assert!(server.link.is_none());
            assert_eq!(server.finish().collect::<Vec<_>>(), [key]);
            assert_eq!(observer.read(&mut [0u8; 1])?, 0);
            drop(witness);
            assert_eq!(client.finish().count(), 0);
            Ok(())
        })?;
    }
    Ok(())
}

mod timeouts;
