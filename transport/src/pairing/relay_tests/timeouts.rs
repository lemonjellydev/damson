use super::*;
use crate::{Event, FileEvent, ReceiveError, Session};
use damson_core::file::FileName;
use damson_core::history::{Entry, History, Key, Page};
use damson_core::{IncomingKey, MessageKey};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Store {
    previous: Option<String>,
}
impl History for Store {
    type Error = ();
    type Cursor = ();
    fn insert_outgoing(&mut self, _: MessageKey, _: &str) -> Result<bool, ()> {
        Ok(true)
    }
    fn insert_incoming(&mut self, _: IncomingKey, _: &str) -> Result<Option<String>, ()> {
        Ok(self.previous.take())
    }
    fn insert_reply(&mut self, _: IncomingKey, _: &str, _: Key) -> Result<Option<String>, ()> {
        unreachable!()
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
    writer: Mutex<Option<std::thread::ThreadId>>,
    resume: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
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
        *self.1.writer.lock().unwrap() = Some(std::thread::current().id());
        if let Some(resume) = self.1.resume.lock().unwrap().take() {
            resume
                .recv_timeout(until.saturating_duration_since(Instant::now()))
                .map_err(|_| timeout())?;
        }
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

#[test]
fn the_last_decline_finishes_without_blocking_the_invitation_owner() -> io::Result<()> {
    let owner = std::thread::current().id();
    let mut invite = Invitation::create_relayed(&profile("North"), PAIR)?;
    invite.0.as_mut().unwrap().remaining = 1;
    let code = RelayCode::parse(&invite.code()?, |pair| pair == PAIR)?;
    let line = Arc::new(Line::default());
    let (a, b) = streams()?;
    let until = Instant::now() + REQUEST_TIMEOUT;
    invite.begin_relay_receive(Buffered(TestStream(a, PAIR[0]), line.clone()), until)?;
    let mut opening = code.begin_request(&profile("South"), TestStream(b, PAIR[0]), until)?;
    let request = ready(&mut invite, &mut opening, until)?;
    assert_ne!(line.writer.lock().unwrap().take().unwrap(), owner);
    // Poll while the final reply is still in flight. Exhaustion must deny new
    // attempts without closing the connection carrying that reply.
    let (release, resume) = std::sync::mpsc::channel();
    *line.resume.lock().unwrap() = Some(resume);
    invite.begin_decline(request.id(), until)?;
    assert!(invite.pending().is_empty());
    assert!(invite.code().is_err());
    assert!(invite.is_active());
    release.send(()).unwrap();
    assert!(request.decision(until)?.is_none());
    while invite.is_active() {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    assert_ne!(line.writer.lock().unwrap().take().unwrap(), owner);
    Ok(())
}

fn retry_while_reply_is_pending(others: usize) -> io::Result<()> {
    let until = Instant::now() + REQUEST_TIMEOUT;
    let mut invite = Invitation::create_relayed(&profile("North"), PAIR)?;
    let person = profile("South");
    let original = send(&mut invite, &person, 0, until)?;
    let mut unrelated = Vec::new();
    for _ in 0..others {
        unrelated.push(send(&mut invite, &profile("West"), 1, until)?);
    }

    let code = RelayCode::parse(&invite.code()?, |pair| pair == PAIR)?;
    let line = Arc::new(Line::default());
    let (a, b) = streams()?;
    invite.begin_relay_receive(Buffered(TestStream(a, PAIR[0]), line.clone()), until)?;
    let _opening = code.begin_request(&person, TestStream(b, PAIR[0]), until)?;
    let (release, resume) = std::sync::mpsc::channel();
    // Hold READY after the handshake so the other relay can finish first.
    let mut hold = Some(resume);
    while !invite.replacing(original.id()) {
        assert!(Instant::now() < until);
        let event = invite.poll_receive_if(|_| {
            *line.resume.lock().unwrap() = hold.take();
            true
        });
        assert!(event.is_none());
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(invite.interrupter(original.id()).is_err());
    let result = send(&mut invite, &person, 1, until);
    release.send(()).unwrap();
    let latest = result?;
    assert!(!invite.replacing(original.id()));
    loop {
        if let Some(stale) = invite.poll_receive() {
            assert!(stale.is_err());
            break;
        }
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(1));
    }
    let pending = invite.pending();
    assert_eq!(pending.len(), others + 1);
    assert!(pending.contains(&latest.id()));
    assert!(unrelated.iter().all(|other| pending.contains(&other.id())));
    Ok(())
}

#[test]
fn retry_keeps_one_row_while_the_first_reply_is_pending() -> io::Result<()> {
    retry_while_reply_is_pending(0)
}

#[test]
fn retry_reuses_the_last_slot_while_the_first_reply_is_pending() -> io::Result<()> {
    retry_while_reply_is_pending(MAX_PENDING - 1)
}

#[test]
fn a_block_during_the_ready_write_prevents_publication() -> io::Result<()> {
    let mut invite = Invitation::create_relayed(&profile("North"), PAIR)?;
    let code = RelayCode::parse(&invite.code()?, |pair| pair == PAIR)?;
    let (a, b) = streams()?;
    let until = Instant::now() + REQUEST_TIMEOUT;
    invite.begin_relay_receive(TestStream(a, PAIR[0]), until)?;
    let _opening = code.begin_request(&profile("South"), TestStream(b, PAIR[0]), until)?;
    let mut allowed = true;
    loop {
        if let Some(result) = invite.poll_receive_if(|_| std::mem::take(&mut allowed)) {
            assert!(result.is_err());
            assert!(!allowed);
            assert!(invite.pending().is_empty());
            assert_eq!(invite.0.as_ref().unwrap().remaining, MAX_ATTEMPTS - 1);
            return Ok(());
        }
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(1));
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
        let sent = from
            .send(text.into(), until, &mut Store::default())
            .unwrap();
        assert!(matches!(
            to.next_event(until, &mut Store::default()),
            Ok(Event::Received {key, is_new: true}) if key.message == sent.message
        ));
        assert_eq!(
            from.next_event(until, &mut Store::default()),
            Ok(Event::Delivered(sent))
        );
    };
    assert!(a.sync_status("At lunch", until)?);
    assert_eq!(
        b.next_event(until, &mut Store::default()),
        Ok(Event::Status)
    );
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
        assert!(s.uses_v2());
        s.link.as_mut().unwrap().protocol = crate::tls::Protocol::Basic;
        assert!(!s.sync_status("Away", until)?);
        assert!(s.peer_status().is_empty());
    }
    let key = client
        .send("Hello".into(), until, &mut Store::default())
        .unwrap();
    assert!(matches!(
        server.next_event(until, &mut Store::default()),
        Ok(Event::Received { .. })
    ));
    assert_eq!(
        client.next_event(until, &mut Store::default()),
        Ok(Event::Delivered(key))
    );
    client.write(crate::Frame::Status("Hidden".into()), until)?;
    assert_eq!(
        server.next_event(until, &mut Store::default()),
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
            assert!(s.poll_event(soon(), &mut Store::default()).is_err());
        }),
        ("overdue, next_event", 1, |s, _| {
            overdue(s);
            assert!(s.next_event(soon(), &mut Store::default()).is_err());
        }),
        ("overdue, send", 1, |s, _| {
            overdue(s);
            assert!(
                s.send("next".into(), soon(), &mut Store::default())
                    .is_err()
            );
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
            assert!(s.send("next".into(), until, &mut Store::default()).is_err());
        }),
        ("line full, offer_file", 1, |s, l| {
            l.full.store(true, SeqCst);
            let until = Instant::now() + Duration::from_millis(50);
            assert!(s.offer_file(FileName::new("a").unwrap(), 0, until).is_err());
        }),
        ("quiet, next_event with its own limit", 0, |s, _| {
            let until = Instant::now() + Duration::from_millis(50);
            assert!(s.next_event(until, &mut Store::default()).is_err());
        }),
        ("line full, receipt", 1, |s, l| {
            l.full.store(true, SeqCst);
            let until = Instant::now() + Duration::from_millis(50);
            assert!(matches!(
                s.next_event(until, &mut Store::default()),
                Err(ReceiveError::ReceiptLost { .. })
            ));
        }),
        ("finish", 0, |_, _| {}),
    ];
    for (name, interrupted, step) in steps {
        let (mut mine, mut friend, line) = both();
        if name == "line full, receipt" {
            friend
                .send("theirs".into(), soon(), &mut Store::default())
                .unwrap();
        }
        step(&mut mine, &line);
        let _ = mine.finish().count();
        assert_eq!(line.interrupted.load(SeqCst), interrupted, "{name}");
        assert_eq!(line.dropped.load(SeqCst), 1, "{name}");
    }
}

#[test]
fn a_lost_receipt_preserves_the_insert_result() {
    for previous in [None, Some(String::from("theirs"))] {
        let (mut mine, mut friend, line) = both();
        let sent = friend
            .send("theirs".into(), soon(), &mut Store::default())
            .unwrap();
        line.full.store(true, SeqCst);
        let fresh = previous.is_none();
        let until = Instant::now() + Duration::from_millis(100);
        let Err(ReceiveError::ReceiptLost { key, is_new, .. }) =
            mine.next_event(until, &mut Store { previous })
        else {
            panic!("expected an unconfirmed receipt");
        };
        assert_eq!(key.message, sent.message);
        assert_eq!(is_new, fresh);
        assert_eq!(friend.finish().collect::<Vec<_>>(), [sent]);
    }
}

/// The incoming message was committed and its receipt written before a local send timed out.
fn receipt_before(end: fn(&mut Session)) -> Result<Event, ReceiveError<()>> {
    let (mut mine, mut friend, line) = both();
    let key = friend
        .send("theirs".into(), soon(), &mut Store::default())
        .unwrap();
    line.hold.store(true, SeqCst);
    assert!(matches!(
        mine.next_event(soon(), &mut Store::default()),
        Ok(Event::Received { .. })
    ));
    overdue(&mut mine);
    end(&mut mine);
    assert_eq!(mine.finish().map(|k| k.message).collect::<Vec<_>>(), [41]);
    let seen = friend.next_event(soon(), &mut Store::default());
    let open: Vec<_> = friend.finish().collect();
    assert_eq!(
        open.contains(&key),
        !matches!(seen, Ok(Event::Delivered(_)))
    );
    seen
}

#[test]
fn a_text_stays_pending_until_its_receipt_was_read() {
    let blocked = receipt_before(|s| {
        assert!(
            s.send("next".into(), soon(), &mut Store::default())
                .is_err()
        )
    });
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
    let next = |s: &mut Session| match s.next_event(soon(), &mut Store::default()) {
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
    friend.next_event(soon(), &mut Store::default())
}

#[test]
fn a_recent_file_receipt_can_drain_but_a_lost_receipt_never_confirms() {
    let expired = file_before(|s| assert!(s.readable_now().is_err()));
    assert!(matches!(expired, Ok(Event::File(FileEvent::Saved(_)))));
    let blocked = file_before(|s| assert!(s.next_event(soon(), &mut Store::default()).is_err()));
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
    let key = mine
        .send("unconfirmed".into(), soon(), &mut Store::default())
        .unwrap();
    assert!(!line.waiting.lock().unwrap().is_empty());
    mine.disconnect_pending();
    mine.disconnect_pending();
    assert!(mine.link.is_none());
    assert_eq!(mine.finish().collect::<Vec<_>>(), [key]);
    assert_eq!(line.interrupted.load(SeqCst), 1);
    assert_eq!(line.dropped.load(SeqCst), 1);
    assert!(matches!(
        friend.next_event(soon(), &mut Store::default()),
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

#[test]
fn screen_requires_a_live_viewer_and_does_not_consume_text_receipts() -> io::Result<()> {
    use crate::voice::CallEvent;
    use damson_core::voice::{
        SAMPLES,
        screen::{Screen::*, View},
    };
    let (mut a, mut b, _) = both();
    let next = |s: &mut Session| s.next_event(soon(), &mut Store::default()).unwrap();
    let offer = || Offer {
        share: 1,
        audio: true,
    };
    let view = View { share: 1, watch: 1 };
    let picture = || vec![13; 36 * 1024];
    let audio = || Sound(view, Box::new([-91; SAMPLES]));
    assert!(a.supports_screen() && b.supports_screen());
    let mine = a.ring(soon())?;
    assert!(a.screen(mine, offer(), soon()).is_err());
    let Event::Call(CallEvent::Incoming(theirs)) = next(&mut b) else {
        panic!()
    };
    b.answer(theirs, soon())?;
    assert!(next(&mut a) == Event::Call(CallEvent::Connected(mine)));
    assert!(next(&mut b) == Event::Call(CallEvent::Connected(theirs)));
    // With timed audio, both ends send a pulse as soon as they are connected.
    for session in [&mut a, &mut b] {
        assert!(
            !session.timed_audio() || matches!(next(session), Event::Call(CallEvent::Pulse(..)))
        );
    }
    assert!(a.screen(mine, offer(), soon())?);
    assert!(next(&mut b) == Event::Call(CallEvent::Screen(theirs, offer())));
    assert!(a.picture(mine, view, picture()).is_err());
    assert!(a.screen(mine, audio(), soon()).is_err());
    assert!(b.screen(theirs, Watch(view), soon())?);
    assert!(next(&mut a) == Event::Call(CallEvent::Screen(mine, Watch(view))));
    let by_hand = Piece {
        view,
        last: true,
        bytes: vec![13],
    };
    assert!(a.screen(mine, by_hand, soon()).is_err());
    assert!(a.picture(mine, view, picture())?);
    assert!(a.picture(mine, view, picture()).is_err());
    a.advance_picture(mine, soon())?;
    let key = a
        .send("Hello".into(), soon(), &mut Store::default())
        .unwrap();
    // The text overtakes the rest of the picture.
    assert!(next(&mut b) == Event::Call(CallEvent::Ignored));
    assert!(matches!(next(&mut b), Event::Received { .. }));
    let mut events = vec![];
    let until = soon();
    while events.len() < 3 && Instant::now() < until {
        a.advance_picture(mine, soon())?;
        for s in [&mut a, &mut b] {
            let event = s.poll_event(soon(), &mut Store::default()).unwrap();
            events.extend(event.filter(|e| *e != Event::Call(CallEvent::Ignored)));
        }
    }
    assert!(events[0] == Event::Delivered(key));
    assert!(events[1] == Event::Call(CallEvent::Picture(theirs, view, picture())));
    assert!(matches!(events[2], Event::Call(CallEvent::PictureSent(id, _)) if id == mine));
    assert!(a.screen(mine, audio(), soon())?);
    assert!(next(&mut b) == Event::Call(CallEvent::Screen(theirs, audio())));
    b.control(theirs)?.deafen(true);
    assert!(a.screen(mine, audio(), soon())?);
    assert!(next(&mut b) == Event::Call(CallEvent::Ignored));
    b.control(theirs)?.deafen(false);
    assert!(b.screen(theirs, Next(view), soon())?);
    assert!(next(&mut a) == Event::Call(CallEvent::Screen(mine, Next(view))));
    // The sample was already in transit when the viewer clicked Stop.
    assert!(a.screen(mine, audio(), soon())?);
    assert!(b.screen(theirs, Leave(view), soon())?);
    assert!(next(&mut b) == Event::Call(CallEvent::Ignored));
    assert!(next(&mut a) == Event::Call(CallEvent::Screen(mine, Leave(view))));
    assert!(a.picture(mine, view, picture()).is_err());
    assert!(a.screen(mine, audio(), soon()).is_err());
    a.hang_up(mine, soon())?;
    assert!(a.screen(mine, offer(), soon()).is_err());
    a.advance_picture(mine, soon())?;
    assert!(next(&mut b) == Event::Call(CallEvent::Ended(theirs)));
    assert!(next(&mut a) == Event::Call(CallEvent::Ignored));
    let (mut new, peer, _) = both();
    assert!(new.screen(mine, offer(), soon()).is_err());
    for session in [a, b, new, peer] {
        assert_eq!(session.finish().count(), 0);
    }
    Ok(())
}

#[test]
fn a_file_and_a_picture_take_turns_during_a_call() -> io::Result<()> {
    use crate::voice::CallEvent;
    use damson_core::file::CHUNK_BYTES;
    use damson_core::voice::screen::{Screen::*, View};
    let (mut a, mut b, _) = both();
    let next = |s: &mut Session| s.next_event(soon(), &mut Store::default()).unwrap();
    let pause = || std::thread::sleep(Session::CALL_FILE_INTERVAL);
    let mine = a.ring(soon())?;
    let Event::Call(CallEvent::Incoming(theirs)) = next(&mut b) else {
        panic!()
    };
    b.answer(theirs, soon())?;
    let (connected, _) = (next(&mut a), next(&mut b));
    assert!(connected == Event::Call(CallEvent::Connected(mine)));
    for session in [&mut a, &mut b] {
        assert!(
            !session.timed_audio() || matches!(next(session), Event::Call(CallEvent::Pulse(..)))
        );
    }
    let (share, audio) = (1, false);
    let view = View { share, watch: 1 };
    assert!(a.screen(mine, Offer { share, audio }, soon())?);
    next(&mut b);
    assert!(b.screen(theirs, Watch(view), soon())?);
    next(&mut a);
    let name = FileName::new("example.bin").unwrap();
    let file = a.offer_file(name, 9 * CHUNK_BYTES as u64, soon())?;
    let Event::File(FileEvent::Offered { file: offered, .. }) = next(&mut b) else {
        panic!()
    };
    b.accept_file(offered, soon())?;
    assert!(next(&mut a) == Event::File(FileEvent::Accepted(file)));

    let chunk = || vec![3; CHUNK_BYTES];
    a.send_file_chunk(file, chunk(), soon())?;
    assert!(a.picture(mine, view, vec![5; 3 * CHUNK_BYTES])?);
    a.advance_picture(mine, soon())?;
    assert!(matches!(next(&mut b), Event::File(FileEvent::Chunk { .. })));
    assert!(!b.readable_now()?, "the pause applies to both");
    pause();
    a.advance_picture(mine, soon())?;
    assert!(next(&mut b) == Event::Call(CallEvent::Ignored));
    assert!(next(&mut a) == Event::Call(CallEvent::Ignored));
    // Each kind learns from its own confirmations.
    let shorter = Some(Session::CALL_FILE_INTERVAL - Duration::from_millis(5));
    assert_eq!(a.calls.as_ref().unwrap().bulk().pause, shorter);
    let of_file = |a: &Session| a.files.as_ref().unwrap().bulk().pause;
    assert_eq!(of_file(&a), Some(Session::CALL_FILE_INTERVAL));
    // The file has waited long enough, but its chunk is still unconfirmed.
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(a.file_allowance(file), 0);
    b.file_written(offered, CHUNK_BYTES as u64, soon())?;
    assert!(matches!(
        next(&mut a),
        Event::File(FileEvent::Progress { .. })
    ));
    assert_eq!(of_file(&a), shorter);
    assert_eq!(a.file_allowance(file), CHUNK_BYTES);
    // What other chats send counts as well.
    a.send_file_chunk(file, chunk(), soon())?;
    let others = a.bulk();
    let (mut c, _d, _) = both();
    c.share_uplink(others);
    assert!(!c.uplink().admits(0, None, Instant::now()));
    b.hang_up(theirs, soon())?;
    Ok(())
}

#[test]
fn older_sessions_keep_voice_without_screen_sharing() -> io::Result<()> {
    use crate::voice::CallEvent;
    use damson_core::voice::screen::Screen;
    let (mut a, mut b, _) = both();
    for s in [&mut a, &mut b] {
        s.link.as_mut().unwrap().protocol = crate::tls::Protocol::Routing;
        assert!(s.uses_v2());
        assert!(!s.supports_screen());
    }
    let mine = a.ring(soon())?;
    let Event::Call(CallEvent::Incoming(theirs)) =
        b.next_event(soon(), &mut Store::default()).unwrap()
    else {
        panic!()
    };
    b.answer(theirs, soon())?;
    assert!(
        a.next_event(soon(), &mut Store::default()).unwrap()
            == Event::Call(CallEvent::Connected(mine))
    );
    assert!(
        b.next_event(soon(), &mut Store::default()).unwrap()
            == Event::Call(CallEvent::Connected(theirs))
    );
    assert_eq!(
        a.screen(
            mine,
            Screen::Offer {
                share: 1,
                audio: false
            },
            soon()
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::Unsupported
    );
    let voice = || Box::new([24; damson_core::voice::SAMPLES]);
    assert!(a.voice(mine, voice(), soon())?);
    assert!(
        b.next_event(soon(), &mut Store::default()).unwrap()
            == Event::Call(CallEvent::Playback(theirs, voice()))
    );
    assert_eq!(a.finish().count(), 0);
    assert_eq!(b.finish().count(), 0);
    Ok(())
}
