use super::*;
use crate::{Event, FileEvent, ReceiveError, Session};
use damson_core::file::FileName;
use damson_core::history::{Entry, History, Key, Page};
use damson_core::{IncomingKey, MessageKey};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

struct Store;
impl History for Store {
    type Error = ();
    type Cursor = ();
    fn insert_outgoing(&mut self, _: MessageKey, _: &str) -> Result<bool, ()> {
        Ok(true)
    }
    fn insert_incoming(&mut self, _: IncomingKey, _: &str) -> Result<Option<String>, ()> {
        Ok(None)
    }
    fn save_confirmation(&mut self, _: MessageKey) -> Result<(), ()> {
        Ok(())
    }
    fn find(&self, _: Key) -> Result<Option<Entry>, ()> {
        unreachable!()
    }
    fn page(&mut self, _: PeerId, _: Option<&()>) -> Result<Page<()>, ()> {
        unreachable!()
    }
}

#[derive(Default)]
struct Line {
    /// Written, but not sent yet.
    waiting: Mutex<Vec<u8>>,
    hold: AtomicBool,
    /// Nothing can be written at all.
    full: AtomicBool,
    reading: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
    interrupted: AtomicUsize,
    dropped: AtomicUsize,
}

/// Model a relay that drains on drop and discards buffered data on interruption.
struct Buffered(TestStream, Arc<Line>);
impl RelayStream for Buffered {
    fn route(&self) -> RelayRoute {
        self.0.route()
    }
    fn read_until(&mut self, data: &mut [u8], until: Instant) -> io::Result<usize> {
        if let Some(notify) = self.1.reading.lock().unwrap().take() {
            notify.send(()).unwrap();
        }
        self.0.read_until(data, until)
    }
    fn write_until(&mut self, data: &[u8], until: Instant) -> io::Result<usize> {
        if self.1.full.load(SeqCst) {
            std::thread::sleep(until.saturating_duration_since(Instant::now()));
            return Err(timeout());
        }
        if self.1.hold.load(SeqCst) {
            self.1.waiting.lock().unwrap().extend_from_slice(data);
            return Ok(data.len());
        }
        self.0.write_until(data, until)
    }
    fn readable(&mut self, until: Option<Instant>) -> io::Result<bool> {
        self.0.readable(until)
    }
    fn interrupt(&self) -> Box<dyn FnOnce() + Send> {
        let (line, close) = (self.1.clone(), self.0.interrupt());
        Box::new(move || {
            line.interrupted.fetch_add(1, SeqCst);
            line.waiting.lock().unwrap().clear();
            close();
        })
    }
}
impl Drop for Buffered {
    fn drop(&mut self) {
        self.1.dropped.fetch_add(1, SeqCst);
        let TestStream(stream, _) = &mut self.0;
        let _ = stream.write_all(&self.1.waiting.lock().unwrap());
    }
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(2)
}

#[test]
fn dropping_handles_after_each_handoff_preserves_both_chat_directions() -> io::Result<()> {
    let until = Instant::now() + REQUEST_TIMEOUT;
    let mut invite = Invitation::create_relayed(&profile("North"), PAIR)?;
    let waiting = send(&mut invite, &profile("South"), 0, until)?;
    let id = waiting.id();
    let decision = waiting.interrupter()?;
    let approval = invite.interrupter(id)?;
    let caller = std::thread::spawn(move || waiting.decision(until));
    let host = invite.approve(id, until)?;
    let guest = caller.join().unwrap()?.unwrap();
    drop((approval, decision));

    let host_ready = host.interrupter()?;
    let guest_ready = guest.interrupter()?;
    let caller = std::thread::spawn(move || guest.start_chat(PeerId(1), until));
    let mut a = host.start_chat(PeerId(2), until)?;
    let mut b = caller.join().unwrap()?;
    drop((host_ready, guest_ready));

    let exchange = |from: &mut Session, to: &mut Session, text: &str| {
        let sent = from.send(text.into(), until, &mut Store).unwrap();
        assert!(matches!(
            to.next_event(until, &mut Store),
            Ok(Event::Received {key, is_new: true}) if key.message == sent.message
        ));
        assert_eq!(
            from.next_event(until, &mut Store),
            Ok(Event::Delivered(sent))
        );
    };
    assert!(a.sync_status("At lunch", until)?);
    assert_eq!(b.next_event(until, &mut Store), Ok(Event::Status));
    assert_eq!(b.peer_status(), "At lunch");
    assert_eq!(a.peer_status(), "");
    assert!(!a.sync_status("At lunch", until)?);
    // The status frame cannot acknowledge the next outgoing message.
    exchange(&mut a, &mut b, "hello");
    exchange(&mut b, &mut a, "reply");
    Ok(())
}

#[test]
fn a_status_requires_agreement_before_sending_or_receiving() -> io::Result<()> {
    let north = profile("North");
    let south = profile("South");
    let mut secret = [0; 32];
    rand::fill(&mut secret).unwrap();
    let route = PAIR[0];
    let (a, b) = streams()?;
    let until = Instant::now() + REQUEST_TIMEOUT;
    let (mut client, mut server) = std::thread::scope(|scope| -> io::Result<_> {
        let join = scope.spawn(|| {
            Session::reconnect_relayed(
                TestStream(a, route),
                route,
                Role::Client,
                &north,
                saved(2, &south, &secret),
                until,
            )
        });
        let listener = Session::reconnect_relayed(
            TestStream(b, route),
            route,
            Role::Server,
            &south,
            saved(1, &north, &secret),
            until,
        )?;
        Ok((join.join().unwrap()?, listener))
    })?;
    for s in [&mut client, &mut server] {
        assert!(s.supports_status());
        s.link.as_mut().unwrap().status_supported = false;
        assert!(!s.sync_status("Away", until)?);
        assert!(s.peer_status().is_empty());
    }
    let key = client.send("Hello".into(), until, &mut Store).unwrap();
    assert!(matches!(
        server.next_event(until, &mut Store),
        Ok(Event::Received { .. })
    ));
    assert_eq!(
        client.next_event(until, &mut Store),
        Ok(Event::Delivered(key))
    );
    client.write(crate::Frame::Status("Hidden".into()), until)?;
    assert_eq!(
        server.next_event(until, &mut Store),
        Err(ReceiveError::Closed(io::ErrorKind::InvalidData))
    );
    assert!(server.peer_status().is_empty());
    assert_eq!(client.finish().count(), 0);
    assert_eq!(server.finish().count(), 0);
    Ok(())
}

#[test]
fn interrupting_a_relay_decision_wakes_a_read_in_progress() -> io::Result<()> {
    let until = Instant::now() + REQUEST_TIMEOUT;
    let mut invite = Invitation::create_relayed(&profile("North"), PAIR)?;
    let code = RelayCode::parse(&invite.code()?, |pair| pair == PAIR)?;
    let (a, b) = streams()?;
    let line = Arc::new(Line::default());
    invite.begin_relay_receive(TestStream(a, PAIR[0]), until)?;
    let client = Buffered(TestStream(b, PAIR[0]), line.clone());
    let mut opening = code.begin_request(&profile("South"), client, until)?;
    let waiting = ready(&mut invite, &mut opening, until)?;
    let stop = waiting.interrupter()?;
    let (notify, reading) = std::sync::mpsc::sync_channel(1);
    *line.reading.lock().unwrap() = Some(notify);
    let job = std::thread::spawn(move || waiting.decision(until));
    // Keep the inviter open and silent until the read begins.
    reading.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(!job.is_finished());
    let limit = soon();
    assert!(limit < until);
    stop();
    assert!(matches!(job.join().unwrap(), Err(e) if e.kind() == io::ErrorKind::ConnectionAborted));
    assert!(Instant::now() < limit);
    assert_eq!(line.interrupted.load(SeqCst), 1);
    assert!(invite.is_active());
    Ok(())
}

fn both() -> (Session, Session, Arc<Line>) {
    let (north, south) = (profile("North"), profile("South"));
    let mut secret = [0; 32];
    rand::fill(&mut secret).unwrap();
    let (left, right) = streams().unwrap();
    let line = Arc::new(Line::default());
    let until = Instant::now() + REQUEST_TIMEOUT;
    let route = PAIR[0];
    let mine = Buffered(TestStream(left, route), line.clone());
    let sessions = std::thread::scope(|s| {
        let friend = s.spawn(|| {
            let saved = saved(2, &north, &secret);
            Session::reconnect_relayed(
                TestStream(right, route),
                route,
                Role::Client,
                &south,
                saved,
                until,
            )
        });
        let saved = saved(1, &south, &secret);
        let mine = Session::reconnect_relayed(mine, route, Role::Server, &north, saved, until);
        (mine.unwrap(), friend.join().unwrap().unwrap())
    });
    (sessions.0, sessions.1, line)
}

/// Start a text whose receipt is already due.
fn overdue(mine: &mut Session) {
    mine.pending
        .start(41, "mine", Instant::now(), |_, _| Ok::<_, ()>(true))
        .unwrap();
}

#[test]
fn expired_work_interrupts_an_idle_relay_but_normal_shutdown_does_not() {
    type Step = fn(&mut Session, &Line);
    let steps: [(&str, usize, Step); 11] = [
        ("overdue, readable_now", 1, |s, _| {
            overdue(s);
            assert!(s.readable_now().is_err());
        }),
        ("overdue, wait_readable", 1, |s, _| {
            overdue(s);
            assert!(s.wait_readable(soon()).is_err());
        }),
        ("overdue, poll_event", 1, |s, _| {
            overdue(s);
            assert!(s.poll_event(soon(), &mut Store).is_err());
        }),
        ("overdue, next_event", 1, |s, _| {
            overdue(s);
            assert!(s.next_event(soon(), &mut Store).is_err());
        }),
        ("overdue, send", 1, |s, _| {
            overdue(s);
            assert!(s.send("next".into(), soon(), &mut Store).is_err());
        }),
        ("overdue, offer_file", 1, |s, _| {
            overdue(s);
            assert!(
                s.offer_file(FileName::new("a").unwrap(), 0, soon())
                    .is_err()
            );
        }),
        ("line full, send", 1, |s, l| {
            l.full.store(true, SeqCst);
            let until = Instant::now() + Duration::from_millis(50);
            assert!(s.send("next".into(), until, &mut Store).is_err());
        }),
        ("line full, offer_file", 1, |s, l| {
            l.full.store(true, SeqCst);
            let until = Instant::now() + Duration::from_millis(50);
            assert!(s.offer_file(FileName::new("a").unwrap(), 0, until).is_err());
        }),
        ("quiet, next_event with its own limit", 0, |s, _| {
            let until = Instant::now() + Duration::from_millis(50);
            assert!(s.next_event(until, &mut Store).is_err());
        }),
        ("line full, receipt", 1, |s, l| {
            l.full.store(true, SeqCst);
            let until = Instant::now() + Duration::from_millis(50);
            assert!(matches!(
                s.next_event(until, &mut Store),
                Err(ReceiveError::ReceiptLost(..))
            ));
        }),
        ("finish", 0, |_, _| {}),
    ];
    for (name, interrupted, step) in steps {
        let (mut mine, mut friend, line) = both();
        if name == "line full, receipt" {
            friend.send("theirs".into(), soon(), &mut Store).unwrap();
        }
        step(&mut mine, &line);
        let _ = mine.finish().count();
        assert_eq!(line.interrupted.load(SeqCst), interrupted, "{name}");
        assert_eq!(line.dropped.load(SeqCst), 1, "{name}");
    }
}

/// The incoming message was committed and its receipt written before a local send timed out.
fn receipt_before(end: fn(&mut Session)) -> Result<Event, ReceiveError<()>> {
    let (mut mine, mut friend, line) = both();
    let key = friend.send("theirs".into(), soon(), &mut Store).unwrap();
    line.hold.store(true, SeqCst);
    assert!(matches!(
        mine.next_event(soon(), &mut Store),
        Ok(Event::Received { .. })
    ));
    overdue(&mut mine);
    end(&mut mine);
    assert_eq!(mine.finish().map(|k| k.message).collect::<Vec<_>>(), [41]);
    let seen = friend.next_event(soon(), &mut Store);
    let open: Vec<_> = friend.finish().collect();
    assert_eq!(
        open.contains(&key),
        !matches!(seen, Ok(Event::Delivered(_)))
    );
    seen
}

#[test]
fn a_text_stays_pending_until_its_receipt_was_read() {
    let blocked = receipt_before(|s| assert!(s.send("next".into(), soon(), &mut Store).is_err()));
    assert!(matches!(blocked, Ok(Event::Delivered(_))));
    let expired = receipt_before(|s| assert!(s.readable_now().is_err()));
    assert!(matches!(expired, Ok(Event::Delivered(_))));
    let lost = receipt_before(|s| s.link.take().unwrap().interrupt_relay());
    assert!(matches!(lost, Err(ReceiveError::Closed(_))));
    let kept = receipt_before(|s| drop(s.link.take()));
    assert!(matches!(kept, Ok(Event::Delivered(_))));
}

/// File publication and its receipt preceded the timeout of an unrelated outgoing text.
fn file_before(end: fn(&mut Session)) -> Result<Event, ReceiveError<()>> {
    let (mut mine, mut friend, line) = both();
    let next = |s: &mut Session| match s.next_event(soon(), &mut Store) {
        Ok(Event::File(e)) => e,
        other => panic!("{other:?}"),
    };
    let theirs = friend
        .offer_file(FileName::new("a").unwrap(), 0, soon())
        .unwrap();
    let FileEvent::Offered { file, .. } = next(&mut mine) else {
        panic!()
    };
    mine.accept_file(file, soon()).unwrap();
    assert!(matches!(next(&mut friend), FileEvent::Accepted(_)));
    friend.end_file(theirs, soon()).unwrap();
    assert!(matches!(next(&mut mine), FileEvent::Complete { .. }));
    line.hold.store(true, SeqCst);
    mine.confirm_file(file, Duration::from_secs(2), || Ok(()))
        .unwrap();
    overdue(&mut mine);
    end(&mut mine);
    assert_eq!(mine.finish().map(|k| k.message).collect::<Vec<_>>(), [41]);
    friend.next_event(soon(), &mut Store)
}

#[test]
fn a_recent_file_receipt_can_drain_but_a_lost_receipt_never_confirms() {
    let expired = file_before(|s| assert!(s.readable_now().is_err()));
    assert!(matches!(expired, Ok(Event::File(FileEvent::Saved(_)))));
    let blocked = file_before(|s| assert!(s.next_event(soon(), &mut Store).is_err()));
    assert!(matches!(blocked, Ok(Event::File(FileEvent::Saved(_)))));
    let stale = file_before(|s| {
        s.pending.last_receipt = Some(Instant::now() - crate::RECEIPT_DRAIN);
        assert!(s.readable_now().is_err());
    });
    assert!(matches!(stale, Err(ReceiveError::Closed(_))));
    let lost = file_before(|s| s.link.take().unwrap().interrupt_relay());
    assert!(matches!(lost, Err(ReceiveError::Closed(_))));
    let kept = file_before(|s| drop(s.link.take()));
    assert!(matches!(kept, Ok(Event::File(FileEvent::Saved(_)))));
}

#[test]
fn explicit_offline_retires_an_unconfirmed_attempt_only_once() {
    let (mut mine, mut friend, line) = both();
    mine.disconnect_pending();
    assert!(mine.link.is_some());
    line.hold.store(true, SeqCst);
    let key = mine.send("unconfirmed".into(), soon(), &mut Store).unwrap();
    assert!(!line.waiting.lock().unwrap().is_empty());
    mine.disconnect_pending();
    mine.disconnect_pending();
    assert!(mine.link.is_none());
    assert_eq!(mine.finish().collect::<Vec<_>>(), [key]);
    assert_eq!(line.interrupted.load(SeqCst), 1);
    assert_eq!(line.dropped.load(SeqCst), 1);
    assert!(matches!(
        friend.next_event(soon(), &mut Store),
        Err(ReceiveError::Closed(_))
    ));
    assert_eq!(friend.finish().count(), 0);
}

#[test]
fn explicit_offline_preserves_a_recent_text_receipt() {
    let result = receipt_before(Session::disconnect_pending);
    assert!(matches!(result, Ok(Event::Delivered(_))));
}

#[test]
fn explicit_offline_preserves_a_recent_file_receipt() {
    let result = file_before(Session::disconnect_pending);
    assert!(matches!(result, Ok(Event::File(FileEvent::Saved(_)))));
}

#[test]
fn explicit_offline_retires_a_stale_receipt_without_confirming_it() {
    let result = file_before(|session| {
        session.pending.last_receipt = Some(Instant::now() - crate::RECEIPT_DRAIN);
        session.disconnect_pending();
    });
    assert!(matches!(result, Err(ReceiveError::Closed(_))));
}

#[test]
fn revoking_contact_discards_even_recent_receipts() {
    for result in [
        receipt_before(Session::interrupt),
        file_before(Session::interrupt),
    ] {
        assert!(matches!(result, Err(ReceiveError::Closed(_))));
    }
}

#[test]
fn revoking_contact_interrupts_even_without_a_pending_text() {
    let (mut mine, _friend, line) = both();
    mine.interrupt();
    mine.interrupt();
    assert_eq!(line.interrupted.load(SeqCst), 1);
    assert_eq!(mine.finish().count(), 0);
}
