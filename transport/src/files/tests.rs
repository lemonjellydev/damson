use super::*;
use crate::voice::{CallEvent as V, CallId, Controls};
use damson_core::voice::{Packet as Voice, Samples};

fn sound(seed: i16) -> Samples {
    Box::new(std::array::from_fn(|i| {
        seed.wrapping_add((i as i16).wrapping_mul(431))
    }))
}
fn listen(session: &mut Session) -> V {
    let mut store = Messages::default();
    let Event::Call(e) = session.next_event(deadline(), &mut store).unwrap() else {
        panic!()
    };
    assert!(store.received.is_none() && store.sent.is_none() && !store.confirmed);
    e
}
fn ring_pair(a: &mut Session, b: &mut Session) -> (CallId, CallId) {
    let ours = a.ring(deadline()).unwrap();
    let V::Incoming(theirs) = listen(b) else {
        panic!()
    };
    assert!(ours != theirs);
    (ours, theirs)
}
fn call(a: &mut Session, b: &mut Session) -> (CallId, CallId) {
    let (x, y) = ring_pair(a, b);
    b.answer(y, deadline()).unwrap();
    assert_eq!(listen(a), V::Connected(x));
    assert_eq!(listen(b), V::Connected(y));
    first_pulse(a);
    first_pulse(b);
    (x, y)
}
/// With timed audio, both ends send one as soon as they are connected.
fn first_pulse(session: &mut Session) {
    if session.timed_audio() {
        assert!(matches!(listen(session), V::Pulse(..)));
    }
}

fn upload_with_two_chunks_in_flight(a: &mut Session, b: &mut Session) -> io::Result<FileId> {
    let (file, _) = start(a, b, 3 * CHUNK_BYTES as u64)?;
    for _ in 0..2 {
        a.send_file_chunk(file, vec![7; CHUNK_BYTES], deadline())?;
        assert!(matches!(next(b), FileEvent::Chunk { .. }));
    }
    assert_eq!(a.file_allowance(file), CHUNK_BYTES);
    Ok(file)
}

#[test]
fn dialing_limits_the_upload_until_decline_or_cancellation() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let file = upload_with_two_chunks_in_flight(&mut a, &mut b)?;
    let (x, y) = ring_pair(&mut a, &mut b);
    assert_eq!(a.file_allowance(file), 0);
    b.hang_up(y, deadline())?;
    assert_eq!(listen(&mut a), V::Ended(x));
    assert_eq!(a.file_allowance(file), CHUNK_BYTES);

    let redial = a.ring(deadline())?;
    assert_eq!(a.file_allowance(file), 0);
    a.hang_up(redial, deadline())?;
    assert_eq!(a.file_allowance(file), CHUNK_BYTES);
    Ok(())
}

#[test]
fn a_call_on_another_session_limits_only_this_upload() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let file = upload_with_two_chunks_in_flight(&mut a, &mut b)?;
    a.limit_upload(true);
    assert_eq!(a.file_allowance(file), 0);
    assert!(
        a.send_file_chunk(file, vec![7; CHUNK_BYTES], deadline())
            .is_err()
    );
    // Ending a call on this session leaves the other limit in place.
    let call = a.ring(deadline())?;
    a.hang_up(call, deadline())?;
    assert_eq!(a.file_allowance(file), 0);
    a.limit_upload(false);
    assert_eq!(a.file_allowance(file), CHUNK_BYTES);
    // The peer sees ordinary file traffic throughout.
    a.send_file_chunk(file, vec![7; CHUNK_BYTES], deadline())?;
    assert!(matches!(listen(&mut b), V::Incoming(_)));
    assert!(matches!(listen(&mut b), V::Ended(_)));
    assert!(matches!(next(&mut b), FileEvent::Chunk { .. }));
    Ok(())
}

#[test]
fn an_incoming_call_only_limits_uploads_after_local_acceptance() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let (x, y) = ring_pair(&mut a, &mut b);
    let file = upload_with_two_chunks_in_flight(&mut b, &mut a)?;
    b.answer(y, deadline())?;
    assert_eq!(b.file_allowance(file), 0);
    assert_eq!(listen(&mut a), V::Connected(x));
    assert_eq!(listen(&mut b), V::Connected(y));
    assert_eq!(b.file_allowance(file), 0);
    b.hang_up(y, deadline())?;
    assert_eq!(b.file_allowance(file), CHUNK_BYTES);
    Ok(())
}

#[test]
fn voice_reduces_the_window_even_when_a_file_was_already_going() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let (file, incoming) = start(&mut a, &mut b, 65_537)?;
    let bytes = || vec![7; 4096];
    for i in 0..3 {
        assert_eq!(a.file_allowance(file), 4096);
        a.send_file_chunk(file, bytes(), deadline())?;
        assert!(matches!(next(&mut b),FileEvent::Chunk{offset,..}if offset==4096*i));
    }
    let (x, y) = call(&mut a, &mut b);
    assert_eq!(a.file_allowance(file), 0);
    assert!(a.send_file_chunk(file, bytes(), deadline()).is_err());
    // Advance the pacing clock without delaying the test.
    let sending = a.files.as_mut().unwrap().outgoing.active.as_mut().unwrap();
    sending.sent_at = Some(Instant::now() - Duration::from_secs(1));
    sending.pace = Pace::known();
    for i in 1..=2 {
        b.file_written(incoming, i * 4096, deadline())?;
        assert_eq!(
            next(&mut a),
            FileEvent::Progress {
                file,
                written: i * 4096
            }
        );
        assert_eq!(a.file_allowance(file), if i == 1 { 0 } else { 4096 });
    }
    a.send_file_chunk(file, bytes(), deadline())?;
    assert!(matches!(
        next(&mut b),
        FileEvent::Chunk { offset: 12288, .. }
    ));
    assert_eq!(a.file_allowance(file), 0);
    assert!(a.send_file_chunk(file, bytes(), deadline()).is_err());
    a.hang_up(x, deadline())?;
    assert_eq!(listen(&mut b), V::Ended(y));
    assert_eq!(listen(&mut a), V::Ignored);
    assert_eq!(a.file_allowance(file), 4096);
    a.send_file_chunk(file, bytes(), deadline())?;
    assert!(matches!(
        next(&mut b),
        FileEvent::Chunk { offset: 16384, .. }
    ));
    Ok(())
}

#[test]
fn a_late_confirmation_during_a_call_holds_back_the_file() -> io::Result<()> {
    let (mut a, mut b) = sessions()?;
    let (file, incoming) = start(&mut a, &mut b, 65_537)?;
    let late = || std::thread::sleep(Duration::from_millis(210));
    let send = |a: &mut Session, b: &mut Session| {
        a.send_file_chunk(file, vec![7; 4096], deadline()).unwrap();
        assert!(matches!(next(b), FileEvent::Chunk { .. }));
    };
    let confirm = |a: &mut Session, b: &mut Session, chunks: u64| {
        b.file_written(incoming, chunks * 4096, deadline()).unwrap();
        assert!(matches!(next(a), FileEvent::Progress { .. }));
    };
    let (x, y) = call(&mut a, &mut b);
    send(&mut a, &mut b);
    confirm(&mut a, &mut b, 1);
    late();
    send(&mut a, &mut b);
    late();
    assert_eq!(a.file_allowance(file), 0, "one chunk at a time");
    confirm(&mut a, &mut b, 2);
    assert_eq!(a.file_allowance(file), 0, "the queue has to drain");
    late();
    assert_eq!(a.file_allowance(file), 4096);
    send(&mut a, &mut b);
    late();
    confirm(&mut a, &mut b, 3);
    assert_eq!(a.file_allowance(file), 0, "the queue has to drain");

    // Without a call the full window is available at once, and the next call
    // starts without the pause.
    a.hang_up(x, deadline())?;
    assert_eq!(listen(&mut b), V::Ended(y));
    assert_eq!(listen(&mut a), V::Ignored);
    for _ in 0..3 {
        assert_eq!(a.file_allowance(file), 4096);
        send(&mut a, &mut b);
    }
    let sending = a.files.as_ref().unwrap().outgoing.active.as_ref().unwrap();
    assert!(sending.pace.has_room(0, sending.sent_at, Instant::now()));
    Ok(())
}

#[test]
fn voice_both_must_consent_before_any_samples() {
    let (mut a, mut b) = sessions().unwrap();
    let (x, y) = ring_pair(&mut a, &mut b);
    assert!(a.voice(x, sound(1), deadline()).is_err());
    assert!(b.voice(y, sound(2), deadline()).is_err());
    assert!(!b.readable_now().unwrap() && !a.readable_now().unwrap());
    assert!(a.answer(x, deadline()).is_err());
    assert!(b.answer(x, deadline()).is_err());
    b.answer(y, deadline()).unwrap();
    assert!(b.voice(y, sound(3), deadline()).is_err());
    assert_eq!(listen(&mut a), V::Connected(x));
    assert!(a.voice(x, sound(4), deadline()).unwrap());
    assert_eq!(listen(&mut b), V::Connected(y));
    first_pulse(&mut b);
    assert_eq!(listen(&mut b), V::Playback(y, sound(4)));
    first_pulse(&mut a);
    assert!(b.voice(y, sound(-7), deadline()).unwrap());
    assert_eq!(listen(&mut a), V::Playback(x, sound(-7)));
}

#[test]
fn voice_deafen_preserves_the_previous_mute_state() {
    for initially in [false, true] {
        let mut c = Controls::default();
        c.mute(initially);
        c.deafen(true);
        assert!(c.muted() && c.deafened());
        c.mute(!initially);
        c.deafen(false);
        assert_eq!(c.muted(), initially);
        assert!(!c.deafened());
    }
    let (mut a, mut b) = sessions().unwrap();
    let (x, y) = call(&mut a, &mut b);
    a.control(x).unwrap().mute(true);
    assert!(!a.voice(x, sound(2), deadline()).unwrap());
    assert!(b.voice(y, sound(3), deadline()).unwrap());
    assert_eq!(listen(&mut a), V::Playback(x, sound(3)));
    a.control(x).unwrap().deafen(true);
    assert!(b.voice(y, sound(4), deadline()).unwrap());
    assert_eq!(listen(&mut a), V::Ignored);
    assert!(!a.voice(x, sound(5), deadline()).unwrap());
    a.control(x).unwrap().deafen(false);
    assert!(!a.voice(x, sound(6), deadline()).unwrap());
    a.control(x).unwrap().mute(false);
    assert!(a.voice(x, sound(7), deadline()).unwrap());
    assert_eq!(listen(&mut b), V::Playback(y, sound(7)));
}

#[test]
fn voice_end_during_answer_never_connects_the_other_side() {
    let (mut a, mut b) = sessions().unwrap();
    let (x, y) = ring_pair(&mut a, &mut b);
    b.answer(y, deadline()).unwrap();
    a.hang_up(x, deadline()).unwrap();
    assert_eq!(listen(&mut a), V::Ignored);
    assert_eq!(listen(&mut b), V::Ended(y));
    assert_eq!(listen(&mut a), V::Ignored);
    let (v, w) = call(&mut b, &mut a);
    assert!(x != w && v != y);
    assert!(a.hang_up(x, deadline()).is_err());
    assert!(a.voice(x, sound(2), deadline()).is_err());
    assert!(a.voice(w, sound(8), deadline()).unwrap());
    assert_eq!(listen(&mut b), V::Playback(v, sound(8)));
}

#[test]
fn voice_crossed_invitations_and_crossed_ends_stay_independent() {
    let (mut a, mut b) = sessions().unwrap();
    let x = a.ring(deadline()).unwrap();
    let y = b.ring(deadline()).unwrap();
    assert_eq!(listen(&mut a), V::Crossed(x));
    assert_eq!(listen(&mut b), V::Crossed(y));
    assert_eq!(listen(&mut a), V::Ended(x));
    assert_eq!(listen(&mut b), V::Ended(y));
    for p in [&mut a, &mut b] {
        assert_eq!(listen(p), V::Ignored);
    }
    let (x, y) = call(&mut a, &mut b);
    assert!(a.voice(x, sound(4), deadline()).unwrap());
    a.hang_up(x, deadline()).unwrap();
    b.hang_up(y, deadline()).unwrap();
    assert_eq!(listen(&mut b), V::Ignored);
    for _ in 0..2 {
        for p in [&mut a, &mut b] {
            assert_eq!(listen(p), V::Ignored);
        }
    }
    call(&mut a, &mut b);
}

#[test]
fn voice_unexpected_media_or_sequence_closes_only_the_bad_session() {
    for before in [true, false] {
        let (mut a, mut b) = sessions().unwrap();
        if before {
            ring_pair(&mut a, &mut b);
        } else {
            call(&mut a, &mut b);
        }
        // Session a is the listener, whose first call uses wire number two.
        a.write(
            Frame::Call {
                id: 2,
                packet: Voice::Timed {
                    elapsed_ms: 0,
                    track: damson_core::voice::Track::Voice(u32::from(!before)),
                    samples: sound(1),
                },
            },
            deadline(),
        )
        .unwrap();
        let mut store = Messages::default();
        assert!(matches!(
            b.next_event(deadline(), &mut store),
            Err(crate::ReceiveError::Closed(io::ErrorKind::InvalidData))
        ));
        assert!(b.ring(deadline()).is_err());
        assert!(store.received.is_none() && !store.confirmed);
    }
}

#[test]
fn voice_uses_the_negotiated_format_in_both_directions() {
    use crate::tls::Protocol;
    for version in [
        Protocol::Basic,
        Protocol::Routing,
        Protocol::Screen,
        Protocol::Timed,
        Protocol::Social,
    ] {
        let (mut a, mut b) = sessions().unwrap();
        for session in [&mut a, &mut b] {
            let link = session.link.as_mut().unwrap();
            assert!(link.protocol == Protocol::Social);
            link.protocol = version;
        }
        let (mine, theirs) = call(&mut a, &mut b);
        assert!(a.voice(mine, sound(1), deadline()).unwrap());
        assert_eq!(listen(&mut b), V::Playback(theirs, sound(1)));
        assert!(b.voice(theirs, sound(2), deadline()).unwrap());
        assert_eq!(listen(&mut a), V::Playback(mine, sound(2)));
        let wrong = if version >= Protocol::Timed {
            Voice::Audio {
                sequence: 1,
                samples: sound(3),
            }
        } else {
            Voice::Timed {
                elapsed_ms: 5,
                track: damson_core::voice::Track::Voice(1),
                samples: sound(3),
            }
        };
        a.write(
            Frame::Call {
                id: 2,
                packet: wrong,
            },
            deadline(),
        )
        .unwrap();
        assert!(matches!(
            b.next_event(deadline(), &mut Messages::default()),
            Err(crate::ReceiveError::Closed(io::ErrorKind::InvalidData))
        ));
    }
}

#[test]
fn voice_no_media_or_control_packet_can_confirm_a_text() {
    let (mut a, mut b) = sessions().unwrap();
    let (x, y) = call(&mut a, &mut b);
    let mut sent = Messages::default();
    let mut received = Messages::default();
    let key = a.send("example".into(), deadline(), &mut sent).unwrap();
    b.voice(y, sound(9), deadline()).unwrap();
    assert_eq!(
        a.next_event(deadline(), &mut sent),
        Ok(Event::Call(V::Playback(x, sound(9))))
    );
    assert!(!sent.confirmed);
    b.hang_up(y, deadline()).unwrap();
    assert_eq!(
        a.next_event(deadline(), &mut sent),
        Ok(Event::Call(V::Ended(x)))
    );
    assert!(!sent.confirmed);
    assert!(matches!(
        b.next_event(deadline(), &mut received),
        Ok(Event::Received { is_new: true, .. })
    ));
    assert_eq!(listen(&mut b), V::Ignored);
    assert_eq!(
        a.next_event(deadline(), &mut sent),
        Ok(Event::Delivered(key))
    );
    assert!(sent.confirmed);
}

#[test]
fn voice_decline_and_repeated_rings_cannot_activate_media() {
    let (mut a, mut b) = sessions().unwrap();
    for _ in 0..4 {
        let (x, y) = ring_pair(&mut a, &mut b);
        b.hang_up(y, deadline()).unwrap();
        assert_eq!(listen(&mut a), V::Ended(x));
        assert_eq!(listen(&mut b), V::Ignored);
    }
    let x = a.ring(deadline()).unwrap();
    assert_eq!(listen(&mut b), V::Ignored);
    assert_eq!(listen(&mut a), V::Ended(x));
    assert_eq!(listen(&mut b), V::Ignored);
}

#[test]
fn voice_rejects_bad_frames_before_reading_the_body() {
    for (kind, len) in [(12, 0), (12, 2), (13, 643), (13, 645), (13, u32::MAX)] {
        let mut raw = Vec::from([kind]);
        raw.extend_from_slice(&1u128.to_be_bytes());
        raw.extend_from_slice(&len.to_be_bytes());
        assert!(
            matches!(Frame::read_from(&mut &raw[..]),Err(e) if e.kind()==io::ErrorKind::InvalidData)
        );
    }
    let mut raw = Vec::new();
    Frame::Call {
        id: 1,
        packet: Voice::Ring,
    }
    .write_to(&mut raw)
    .unwrap();
    for packet in [Voice::NoAnswer, Voice::Pulse] {
        let mut bytes = Vec::new();
        let frame = Frame::Call { id: 1, packet };
        frame.write_to(&mut bytes).unwrap();
        assert!(Frame::read_from(&mut &bytes[..]).unwrap() == frame);
    }
    *raw.last_mut().unwrap() = 7;
    assert!(
        matches!(Frame::read_from(&mut &raw[..]),Err(e) if e.kind()==io::ErrorKind::InvalidData)
    );
}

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
    answers: Option<Key>,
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
    fn insert_reply(
        &mut self,
        key: IncomingKey,
        text: &str,
        to: Key,
    ) -> Result<Option<String>, ()> {
        assert!(self.answers.replace(to).is_none());
        self.insert_incoming(key, text)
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
    for len in [
        0, 1, 4_095, 4_096, 4_097, 16_383, 16_384, 16_385, 65_536, 65_537,
    ] {
        let text = (0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        let (id, file) = start(&mut a, &mut b, len as u64)?;
        assert!(
            b.confirm_file(file, RECEIPT_WAIT, || panic!("premature save"))
                .is_err()
        );
        let mut copy = Vec::new();
        for part in text.chunks(4_096) {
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
            for _ in 0..16 {
                a.send_file_chunk(id, vec![2; 4_096], deadline())?;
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
                    written: 4_096
                }
            );
            assert_eq!(a.file_allowance(id), 1);
            Ok(())
        });
        for part in 0..16 {
            let FileEvent::Chunk { offset, bytes, .. } = next(&mut b) else {
                panic!("missing chunk")
            };
            assert_eq!((offset, bytes.len()), (part * 4_096, 4_096));
        }
        assert!(matches!(
            b.next_event(deadline(), &mut incoming).unwrap(),
            Event::Received { .. }
        ));
        assert_eq!(incoming.received.as_deref(), Some("during transfer"));
        assert!(b.file_written(file, 8_192, deadline()).is_err());
        b.file_written(file, 4_096, deadline())?;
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

#[test]
fn names_and_pictures_reach_only_a_friend_who_understands_them() {
    use crate::{Event, ProfileEvent, digest, tls::Protocol};
    use damson_core::details::{Details, Packet, PictureId};
    let bytes: Vec<u8> = (0..40_000).map(|i| (i * 11) as u8).collect();
    let picture = PictureId {
        digest: digest(&bytes),
        size: bytes.len() as u32,
    };
    let shown = Details {
        name: "North".into(),
        picture: Some(picture),
    };
    let store = &mut Messages::default();

    let (mut a, mut b) = sessions().unwrap();
    assert!(b.peer_details().is_none());
    assert!(a.sync_details(&shown, deadline()).unwrap());
    assert!(!a.sync_details(&shown, deadline()).unwrap(), "sent once");
    let event = b.next_event(deadline(), store).unwrap();
    assert_eq!(event, Event::Profile(ProfileEvent::Changed));
    assert_eq!(b.peer_details(), Some(&shown));
    // Nothing is transferred before this side asks for it.
    assert!(!b.pump_pictures(None, deadline()).unwrap());
    b.fetch_picture(PictureId { size: 1, ..picture });
    assert!(
        !b.pump_pictures(None, deadline()).unwrap(),
        "not the offered one"
    );
    b.fetch_picture(picture);
    let received = loop {
        assert!(b.pump_pictures(None, deadline()).unwrap());
        let event = a.next_event(deadline(), store).unwrap();
        assert_eq!(event, Event::Profile(ProfileEvent::Pending));
        assert!(a.pump_pictures(Some(&bytes), deadline()).unwrap());
        match b.next_event(deadline(), store).unwrap() {
            Event::Profile(ProfileEvent::Pending) => {}
            event => break event,
        }
    };
    let whole = Event::Profile(ProfileEvent::Picture(picture, bytes.clone()));
    assert!(received == whole);

    // A version without details gets none and may not send any.
    let (mut a, mut b) = sessions().unwrap();
    for session in [&mut a, &mut b] {
        session.link.as_mut().unwrap().protocol = Protocol::Timed;
    }
    assert!(!a.supports_details() && !a.sync_details(&shown, deadline()).unwrap());
    assert!(!a.pump_pictures(Some(&bytes), deadline()).unwrap());
    let packet = Packet::Details(shown);
    a.write(Frame::Details { id: 0, packet }, deadline())
        .unwrap();
    assert!(matches!(
        b.next_event(deadline(), store),
        Err(crate::ReceiveError::Closed(io::ErrorKind::InvalidData))
    ));
}

#[test]
fn replies_reactions_reading_and_typing_reach_only_a_friend_who_understands_them() {
    use crate::{Event, ReceiveError, SocialEvent, tls::Protocol};
    use damson_core::social::{Packet, Reference, Smileys};
    let store = &mut Messages::default();
    let reply = |id| Frame::Reply {
        id,
        to: Reference {
            own: false,
            message: 5,
        },
        text: "Yes".into(),
    };

    let (mut a, mut b) = sessions().unwrap();
    let peer = b.pending.peer;
    // What A calls the text of the other side is outgoing for B.
    let written = MessageKey {
        recipient: peer,
        message: 5,
    };
    let queued = |session: &crate::Session| {
        let key = MessageKey {
            recipient: session.pending.peer,
            message: 5,
        };
        session.text_frame(9, "Yes".into(), Some(Key::Outgoing(key)))
    };
    let frame = queued(&a);
    assert!(matches!(&frame, Frame::Reply { to, .. } if to.own && to.message == 5));
    a.write(reply(9), deadline()).unwrap();
    let sender = peer;
    let key = IncomingKey { sender, message: 9 };
    let event = b.next_event(deadline(), store).unwrap();
    assert_eq!(event, Event::Received { key, is_new: true });
    assert!(store.answers == Some(Key::Outgoing(written)));
    assert_eq!(
        a.next_event(deadline(), store).unwrap(),
        Event::IgnoredReceipt
    );

    let theirs = Key::Incoming(IncomingKey {
        sender: a.pending.peer,
        message: 5,
    });
    let smileys = Smileys(6);
    assert!(a.send_reaction(theirs, smileys, deadline()).unwrap());
    let other = a.send_reaction(theirs, Smileys(1), deadline());
    assert!(!other.unwrap(), "one at a time");
    let event = b.next_event(deadline(), store).unwrap();
    let reaction = SocialEvent::Reaction(Key::Outgoing(written), smileys);
    assert_eq!(event, Event::Social(reaction));
    b.confirm_reaction(deadline()).unwrap();
    b.confirm_reaction(deadline()).unwrap();
    let event = a.next_event(deadline(), store).unwrap();
    assert_eq!(
        event,
        Event::Social(SocialEvent::Confirmed(theirs, smileys))
    );
    assert!(a.send_reaction(theirs, Smileys(0), deadline()).unwrap());

    assert!(a.sync_read(5, deadline()).unwrap());
    assert!(!a.sync_read(5, deadline()).unwrap(), "sent once");
    assert!(!a.sync_read(6, deadline()).unwrap(), "not within a second");
    assert!(!a.sync_typing(false, deadline()).unwrap(), "nothing to end");
    assert!(a.sync_typing(true, deadline()).unwrap());
    b.next_event(deadline(), store).unwrap();
    let event = b.next_event(deadline(), store).unwrap();
    assert_eq!(event, Event::Social(SocialEvent::Read(written)));
    assert!(!b.peer_typing());
    let event = b.next_event(deadline(), store).unwrap();
    assert_eq!(event, Event::Social(SocialEvent::Typing));
    assert!(b.peer_typing());
    // The text that was being typed ends it.
    let id = 10;
    let text = "Here".into();
    let store = &mut Messages::default();
    a.write(Frame::Message { id, text }, deadline()).unwrap();
    b.next_event(deadline(), store).unwrap();
    assert!(!b.peer_typing());

    // An older version gets none of it and may not send any.
    let packet = Packet::Typing(true);
    for frame in [reply(9), Frame::Social { id: 0, packet }] {
        let (mut a, mut b) = sessions().unwrap();
        for session in [&mut a, &mut b] {
            session.link.as_mut().unwrap().protocol = Protocol::Timed;
        }
        assert!(!a.supports_social());
        let text = queued(&a);
        assert!(matches!(text, Frame::Message { id: 9, text } if text == "Yes"));
        assert!(!a.send_reaction(theirs, smileys, deadline()).unwrap());
        assert!(!a.sync_read(5, deadline()).unwrap());
        assert!(!a.sync_typing(true, deadline()).unwrap());
        a.write(frame, deadline()).unwrap();
        assert!(matches!(
            b.next_event(deadline(), &mut Messages::default()),
            Err(ReceiveError::Closed(io::ErrorKind::InvalidData))
        ));
    }
}
