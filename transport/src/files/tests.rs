use super::*;
use crate::{
    Event, Role,
    tests::{profile, streams},
};
use damson_core::{
    IncomingKey, MessageKey, PeerId,
    history::{Entry, History, Key, Page},
};
const RECEIPT_WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Messages {
    sent: Option<MessageKey>,
    received: Option<String>,
    confirmed: bool,
}

impl History for Messages {
    type Error = ();
    type Cursor = ();
    fn insert_outgoing(&mut self, key: MessageKey, _: &str) -> Result<bool, ()> {
        assert!(self.sent.replace(key).is_none());
        Ok(true)
    }
    fn insert_incoming(&mut self, _: IncomingKey, text: &str) -> Result<Option<String>, ()> {
        assert!(self.received.replace(text.to_owned()).is_none());
        Ok(None)
    }
    fn save_confirmation(&mut self, key: MessageKey) -> Result<(), ()> {
        assert_eq!(self.sent, Some(key));
        self.confirmed = true;
        Ok(())
    }
    fn find(&self, _: Key) -> Result<Option<Entry>, ()> {
        unreachable!()
    }
    fn page(&mut self, _: PeerId, _: Option<&()>) -> Result<Page<()>, ()> {
        unreachable!()
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

fn sessions() -> io::Result<(Session, Session)> {
    let (a, b) = streams()?;
    let north = profile("North");
    let south = profile("South");
    let mut secret = [0; 32];
    rand::fill(&mut secret).unwrap();
    std::thread::scope(|scope| {
        let client = scope.spawn(|| {
            Session::reconnect(
                b,
                Role::Client,
                &south,
                PeerId(7),
                north.public_key(),
                &secret,
                deadline(),
            )
        });
        let server = Session::reconnect(
            a,
            Role::Server,
            &north,
            PeerId(9),
            south.public_key(),
            &secret,
            deadline(),
        )?;
        Ok((server, client.join().unwrap()?))
    })
}

#[test]
fn polling_a_split_message_leaves_other_sessions_usable() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let (mut c, mut d) = sessions()?;
    let mut store = Messages::default();
    let mut bytes = Vec::new();
    Frame::Message {
        id: 8,
        text: "example".into(),
    }
    .write_to(&mut bytes)?;
    for segment in [&bytes[..3], &bytes[3..22]] {
        a.link.as_mut().unwrap().write(segment, deadline())?;
        assert!(b.wait_readable(deadline())?);
        assert_eq!(b.poll_event(deadline(), &mut store), Ok(None));
        assert!(store.received.is_none());
        assert!(!a.readable_now()?);
    }

    let mut sender = Messages::default();
    let key = c
        .send("other chat".into(), deadline(), &mut sender)
        .unwrap();
    let mut receiver = Messages::default();
    assert!(matches!(
        d.next_event(deadline(), &mut receiver),
        Ok(Event::Received { .. })
    ));
    assert_eq!(
        c.next_event(deadline(), &mut sender),
        Ok(Event::Delivered(key))
    );

    let mut tail = bytes[22..].to_vec();
    Frame::Receipt { id: 7 }.write_to(&mut tail)?;
    a.link.as_mut().unwrap().write(&tail, deadline())?;
    assert!(b.wait_readable(deadline())?);
    assert!(matches!(
        b.poll_event(deadline(), &mut store),
        Ok(Some(Event::Received { is_new: true, .. }))
    ));
    assert_eq!(store.received.as_deref(), Some("example"));
    assert_eq!(
        b.poll_event(deadline(), &mut store),
        Ok(Some(Event::IgnoredReceipt))
    );
    assert_eq!(b.poll_event(deadline(), &mut store), Ok(None));
    assert!(b.pending.reading.is_none());
    Ok(())
}

#[test]
fn partial_input_cannot_extend_its_deadline_or_publish_a_message() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let mut store = Messages::default();
    a.link.as_mut().unwrap().write(&[1], deadline())?;
    assert!(b.wait_readable(deadline())?);
    let initial = deadline();
    assert_eq!(b.poll_event(initial, &mut store), Ok(None));
    a.link.as_mut().unwrap().write(&[2], deadline())?;
    assert!(b.wait_readable(deadline())?);
    assert_eq!(b.poll_event(initial + RECEIPT_WAIT, &mut store), Ok(None));
    assert_eq!(b.pending.reading, Some(initial));
    b.pending.reading = Some(Instant::now());
    assert_eq!(
        b.poll_event(deadline(), &mut store),
        Err(crate::ReceiveError::Closed(io::ErrorKind::TimedOut))
    );
    assert!(b.link.is_none() && store.received.is_none());
    Ok(())
}

#[test]
fn a_blocking_read_can_finish_a_polled_frame() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let mut store = Messages::default();
    let mut bytes = Vec::new();
    Frame::Message {
        id: 11,
        text: "resume".into(),
    }
    .write_to(&mut bytes)?;
    a.link.as_mut().unwrap().write(&bytes[..22], deadline())?;
    assert!(b.wait_readable(deadline())?);
    assert_eq!(b.poll_event(deadline(), &mut store), Ok(None));
    a.link.as_mut().unwrap().write(&bytes[22..], deadline())?;
    assert!(matches!(
        b.next_event(deadline(), &mut store),
        Ok(Event::Received { .. })
    ));
    assert_eq!(store.received.as_deref(), Some("resume"));
    assert!(b.pending.reading.is_none());
    Ok(())
}

fn next(session: &mut Session) -> FileEvent {
    let event = session
        .next_event(deadline(), &mut Messages::default())
        .unwrap();
    let Event::File(event) = event else {
        panic!("expected a file event");
    };
    event
}

fn offered(a: &mut Session, b: &mut Session, n: u64) -> io::Result<(FileId, FileId)> {
    let name = FileName::new("example.bin").unwrap();
    let id = a.offer_file(name.clone(), n, deadline())?;
    let FileEvent::Offered {
        file,
        name: incoming,
        size,
    } = next(b)
    else {
        panic!("missing offer")
    };
    assert!(incoming == name && size == n);
    assert_eq!(a.file_allowance(id), 0);
    assert!(a.send_file_chunk(id, vec![1], deadline()).is_err());
    assert!(a.end_file(id, deadline()).is_err());
    assert!(!b.readable_now()?);
    Ok((id, file))
}

fn start(a: &mut Session, b: &mut Session, n: u64) -> io::Result<(FileId, FileId)> {
    let (id, file) = offered(a, b, n)?;
    b.accept_file(file, deadline())?;
    assert_eq!(next(a), FileEvent::Accepted(id));
    Ok((id, file))
}

#[test]
fn empty_and_split_files_need_a_complete_save_before_a_receipt() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    for len in [0, 1, 16_383, 16_384, 16_385, 65_536, 65_537] {
        let text = (0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        let (id, file) = start(&mut a, &mut b, len as u64)?;
        assert!(
            b.confirm_file(file, RECEIPT_WAIT, || panic!("premature save"))
                .is_err()
        );
        let mut copy = Vec::new();
        for part in text.chunks(16_384) {
            assert_eq!(a.file_allowance(id), part.len());
            a.send_file_chunk(id, part.to_vec(), deadline())?;
            let FileEvent::Chunk {
                file: handle,
                offset,
                bytes,
            } = next(&mut b)
            else {
                panic!("missing chunk")
            };
            assert!(handle == file && offset == copy.len() as u64);
            copy.extend_from_slice(&bytes);
            assert!(a.end_file(id, deadline()).is_err());
            let written = copy.len() as u64;
            b.file_written(file, written, deadline())?;
            assert_eq!(next(&mut a), FileEvent::Progress { file: id, written });
        }
        assert_eq!(a.file_allowance(id), 0);
        assert!(a.send_file_chunk(id, vec![1], deadline()).is_err());
        a.end_file(id, deadline())?;
        assert!(a.cancel_file(id, deadline()).is_err());
        let FileEvent::Complete {
            file: handle,
            sha256,
        } = next(&mut b)
        else {
            panic!("missing end")
        };
        assert!(handle == file);
        assert_eq!(aws_lc_rs::digest::digest(&SHA256, &copy).as_ref(), sha256);
        assert_eq!(text, copy);
        assert!(!a.readable_now()?);
        let mut published = false;
        b.confirm_file(file, RECEIPT_WAIT, || {
            published = true;
            Ok(())
        })
        .unwrap();
        assert!(published);
        assert_eq!(next(&mut a), FileEvent::Saved(id));
        assert!(
            b.confirm_file(file, RECEIPT_WAIT, || panic!("double commit"))
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn failed_export_never_acknowledges_delivery() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let (id, file) = start(&mut a, &mut b, 0)?;
    a.end_file(id, deadline())?;
    assert!(matches!(next(&mut b), FileEvent::Complete { .. }));
    b.refuse_file(file, deadline())?;
    assert_eq!(next(&mut a), FileEvent::Stopped(id));
    assert_eq!(next(&mut b), FileEvent::Stopped(file));
    assert!(!a.readable_now()?);
    let (_new, new_file) = offered(&mut a, &mut b, 2)?;
    assert!(b.accept_file(file, deadline()).is_err());
    b.accept_file(new_file, deadline())?;
    Ok(())
}

#[test]
fn published_file_with_failed_history_is_neither_refused_nor_confirmed() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let (id, file) = start(&mut a, &mut b, 0)?;
    a.end_file(id, deadline())?;
    assert!(matches!(next(&mut b), FileEvent::Complete { .. }));
    let outcome = b.confirm_file(
        file,
        RECEIPT_WAIT,
        || Err(io::ErrorKind::StorageFull.into()),
    );
    assert_eq!(
        outcome,
        Err(FileConfirmationError::Record(io::ErrorKind::StorageFull))
    );
    assert!(b.link.is_none());
    assert!(matches!(
        a.next_event(deadline(), &mut Messages::default()),
        Err(crate::ReceiveError::Closed(_))
    ));
    Ok(())
}

#[test]
fn record_and_receipt_failures_have_distinct_outcomes() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let (id, file) = start(&mut a, &mut b, 0)?;
    a.end_file(id, deadline())?;
    assert!(matches!(next(&mut b), FileEvent::Complete { .. }));
    let mut committed = false;
    let outcome = b.confirm_file(file, Duration::ZERO, || {
        committed = true;
        Ok(())
    });
    assert!(committed);
    assert_eq!(
        outcome,
        Err(FileConfirmationError::ReceiptLost(io::ErrorKind::TimedOut))
    );
    assert!(b.link.is_none());
    assert!(matches!(
        a.next_event(deadline(), &mut Messages::default()),
        Err(crate::ReceiveError::Closed(_))
    ));
    Ok(())
}

#[test]
fn a_slow_record_does_not_consume_the_file_receipt_budget() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let (id, file) = start(&mut a, &mut b, 0)?;
    a.end_file(id, deadline())?;
    assert!(matches!(next(&mut b), FileEvent::Complete { .. }));
    b.confirm_file(file, Duration::from_millis(200), || {
        std::thread::sleep(Duration::from_millis(300));
        Ok(())
    })
    .unwrap();
    assert_eq!(next(&mut a), FileEvent::Saved(id));
    Ok(())
}

#[test]
fn simultaneous_offers_and_crossed_stops_are_independent() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let (first, file) = start(&mut a, &mut b, 1)?;
    let (other, reverse) = start(&mut b, &mut a, 1)?;
    assert!(a.accept_file(file, deadline()).is_err());
    a.send_file_chunk(first, vec![7], deadline())?;
    a.cancel_file(first, deadline())?;
    b.refuse_file(file, deadline())?;
    assert_eq!(next(&mut b), FileEvent::Stopping);
    assert_eq!(next(&mut b), FileEvent::Stopped(file));
    assert_eq!(next(&mut a), FileEvent::Stopped(first));
    b.send_file_chunk(other, vec![13], deadline())?;
    assert_eq!(
        next(&mut a),
        FileEvent::Chunk {
            file: reverse,
            offset: 0,
            bytes: vec![13]
        }
    );
    a.file_written(reverse, 1, deadline())?;
    a.refuse_file(reverse, deadline())?;
    assert_eq!(
        next(&mut b),
        FileEvent::Progress {
            file: other,
            written: 1
        }
    );
    assert_eq!(next(&mut b), FileEvent::Stopped(other));
    assert_eq!(next(&mut a), FileEvent::Stopped(reverse));
    let (reused, current) = offered(&mut a, &mut b, 0)?;
    assert!(first != reused && current != file);
    assert!(a.cancel_file(first, deadline()).is_err());
    assert!(b.refuse_file(file, deadline()).is_err());
    Ok(())
}

#[test]
fn progress_limits_outstanding_data_and_preserves_chat_receipts() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let (id, file) = start(&mut a, &mut b, 65_537)?;
    let (mut outgoing, mut incoming) = (Messages::default(), Messages::default());
    std::thread::scope(|scope| -> io::Result<()> {
        let producer = scope.spawn(|| -> io::Result<()> {
            for _ in 0..4 {
                a.send_file_chunk(id, vec![2; 16_384], deadline())?;
            }
            assert_eq!(a.file_allowance(id), 0);
            assert!(a.send_file_chunk(id, vec![1], deadline()).is_err());
            let key = a
                .send("during transfer".into(), deadline(), &mut outgoing)
                .unwrap();
            assert_eq!(
                a.next_event(deadline(), &mut outgoing).unwrap(),
                Event::Delivered(key)
            );
            assert!(outgoing.confirmed);
            assert_eq!(
                next(&mut a),
                FileEvent::Progress {
                    file: id,
                    written: 16_384
                }
            );
            assert_eq!(a.file_allowance(id), 1);
            Ok(())
        });
        for part in 0..4 {
            let FileEvent::Chunk { offset, bytes, .. } = next(&mut b) else {
                panic!("missing chunk")
            };
            assert_eq!((offset, bytes.len()), (part * 16_384, 16_384));
        }
        assert!(matches!(
            b.next_event(deadline(), &mut incoming).unwrap(),
            Event::Received { .. }
        ));
        assert_eq!(incoming.received.as_deref(), Some("during transfer"));
        assert!(b.file_written(file, 32_768, deadline()).is_err());
        b.file_written(file, 16_384, deadline())?;
        producer.join().unwrap()
    })
}

#[test]
fn no_receipt_before_end_and_no_invalid_content() -> io::Result<()> {
    for packet in [Packet::Saved, Packet::Progress(1), Packet::Accept] {
        let (mut a, mut b) = sessions()?;
        let (id, _) = start(&mut a, &mut b, 1)?;
        b.send_packet(1, packet, deadline())?;
        let mut history = Messages::default();
        assert!(matches!(
            a.next_event(deadline(), &mut history),
            Err(crate::ReceiveError::Closed(io::ErrorKind::InvalidData))
        ));
        assert_eq!(a.file_allowance(id), 0);
        assert!(a.link.is_none() && !history.confirmed);
    }
    for (size, accept, packet) in [
        (1, false, Packet::Chunk(vec![1])),
        (1, true, Packet::Chunk(vec![1, 2])),
        (0, true, Packet::End([0; 32])),
        (16_385, true, Packet::Chunk(vec![1])),
        (1, true, Packet::End([0; 32])),
    ] {
        let (mut a, mut b) = sessions()?;
        let (_, file) = if accept {
            start(&mut a, &mut b, size)?
        } else {
            offered(&mut a, &mut b, size)?
        };
        a.send_packet(1, packet, deadline())?;
        assert!(matches!(
            b.next_event(deadline(), &mut Messages::default()),
            Err(crate::ReceiveError::Closed(io::ErrorKind::InvalidData))
        ));
        assert!(
            b.confirm_file(file, RECEIPT_WAIT, || panic!("invalid export"))
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn a_text_receipt_cannot_confirm_a_file_or_a_new_session() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let (old, file) = start(&mut a, &mut b, 0)?;
    a.end_file(old, deadline())?;
    assert!(matches!(next(&mut b), FileEvent::Complete { .. }));
    b.write(Frame::Receipt { id: 1 }, deadline())?;
    assert_eq!(
        a.next_event(deadline(), &mut Messages::default()).unwrap(),
        Event::IgnoredReceipt
    );
    assert!(a.files()?.outgoing.active.is_some());
    drop((a, b));

    let (mut a, mut b) = sessions()?;
    let (_, current) = offered(&mut a, &mut b, 4)?;
    assert!(current != file);
    assert!(b.accept_file(file, deadline()).is_err());
    assert!(a.cancel_file(old, deadline()).is_err());
    b.send_packet(2, Packet::Saved, deadline())?;
    assert!(a.next_event(deadline(), &mut Messages::default()).is_err());
    Ok(())
}

#[test]
fn a_key_change_alone_starts_no_deadline() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let mut store = Messages::default();
    a.link.as_mut().unwrap().renew()?;
    assert!(b.wait_readable(deadline())?);
    assert_eq!(b.poll_event(deadline(), &mut store), Ok(None));
    assert!(b.pending.reading.is_none(), "nothing is being read");
    let mut sender = Messages::default();
    let key = a
        .send("still here".into(), deadline(), &mut sender)
        .unwrap();
    assert!(matches!(
        b.next_event(deadline(), &mut store),
        Ok(Event::Received { .. })
    ));
    assert_eq!(
        a.next_event(deadline(), &mut sender),
        Ok(Event::Delivered(key))
    );
    Ok(())
}

#[test]
fn incomplete_ciphertext_has_a_deadline_even_without_plaintext() -> io::Result<()> {
    for n in [1, 4, 5, 6, 12] {
        let (mut a, mut b) = sessions()?;
        let mut store = Messages::default();
        let link = a.link.as_mut().unwrap();
        link.renew()?;
        let finish = link.split_record(n, deadline())?;
        let initial = deadline();
        while b.pending.reading.is_none() {
            assert!(b.wait_readable(initial)?);
            assert_eq!(b.poll_event(initial, &mut store), Ok(None));
        }
        assert_eq!(b.pending.reading, Some(initial));
        assert!(!b.decoder.started());
        if n == 1 || n == 6 {
            b.pending.reading = Some(Instant::now());
            assert_eq!(
                b.poll_event(deadline(), &mut store),
                Err(crate::ReceiveError::Closed(io::ErrorKind::TimedOut))
            );
            assert!(b.link.is_none() && store.received.is_none());
        } else {
            finish(link)?;
            assert!(b.wait_readable(initial)?);
            assert_eq!(
                b.poll_event(initial, &mut store),
                Ok(Some(Event::IgnoredReceipt))
            );
            assert!(b.pending.reading.is_none());
        }
    }
    Ok(())
}

#[test]
fn every_record_of_a_steady_stream_gets_its_own_time() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let mut store = Messages::default();
    let link = a.link.as_mut().unwrap();
    let finish = link.split_record(6, deadline())?;
    let first = deadline();
    while b.pending.reading.is_none() {
        assert!(b.wait_readable(first)?);
        assert_eq!(b.poll_event(first, &mut store), Ok(None));
    }
    // The end of one record and the start of the next arrive together.
    finish(link)?;
    let finish = link.split_record(6, deadline())?;
    std::thread::sleep(Duration::from_millis(50));
    let second = first + Duration::from_secs(5);
    assert_eq!(
        b.poll_event(second, &mut store),
        Ok(Some(Event::IgnoredReceipt))
    );
    assert_eq!(b.pending.reading, Some(second));
    finish(link)?;
    assert!(b.wait_readable(second)?);
    assert_eq!(
        b.poll_event(second, &mut store),
        Ok(Some(Event::IgnoredReceipt))
    );
    assert!(b.pending.reading.is_none());
    Ok(())
}
