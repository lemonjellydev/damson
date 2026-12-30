//! Sender and viewer grants are scoped to one live call. Both ends validate
//! the same transitions. One pull permits exactly one complete picture.
//! Pictures travel in confirmed pieces, so voice waits behind few of them.
use super::{BURST, Call, CallId, FRAME, Packet, Phase, SILENCE_LIMIT, Session, denied, invalid};
use crate::{Bulk, bulk::Pace};
use damson_core::voice::screen::{MAX_PICTURE, PIECE_BYTES, Screen, View};
use std::io;
use std::time::{Duration, Instant};

pub const PICTURE_INTERVAL: Duration = Duration::from_millis(160);
const CONTROL_INTERVAL: Duration = Duration::from_millis(250);
const CONTROL_BURST: Duration = Duration::from_secs(3);
/// Packets that were sent on time can arrive together after a delay. Accept
/// as many as the longest silence that a call survives can hold back.
const CONTROL_ARRIVAL: Duration = CONTROL_BURST.saturating_add(SILENCE_LIMIT);

#[derive(Default)]
struct Budget {
    last: Option<Instant>,
    credit: Duration,
}

impl Budget {
    fn take(&mut self, now: Instant, cost: Duration, burst: Duration) -> bool {
        self.credit = match self.last.replace(now) {
            None => burst,
            Some(last) => (self.credit + now.saturating_duration_since(last)).min(burst),
        };
        if self.credit < cost {
            return false;
        }
        self.credit -= cost;
        true
    }
}

#[derive(Default)]
struct Stream {
    share: u32,
    watch: u32,
    open: bool,
    watching: bool,
    audio: bool,
    requested: bool,
    sound: Budget,
}

impl Stream {
    fn matches(&self, view: View) -> bool {
        self.open && self.watching && self.share == view.share && self.watch == view.watch
    }

    fn offer(&mut self, share: u32, audio: bool) -> io::Result<()> {
        if self.open || self.share.checked_add(1) != Some(share) {
            return Err(invalid());
        }
        self.share = share;
        self.watch = 0;
        self.open = true;
        self.audio = audio;
        Ok(())
    }

    fn watch(&mut self, view: View) -> io::Result<()> {
        if !self.open
            || self.share != view.share
            || self.watching
            || self.watch.checked_add(1) != Some(view.watch)
        {
            return Err(invalid());
        }
        self.watch = view.watch;
        self.watching = true;
        self.requested = true;
        Ok(())
    }

    fn leave(&mut self) {
        self.watching = false;
        self.requested = false;
    }
}

/// A picture on its way to the viewer.
struct Outgoing {
    view: View,
    bytes: Vec<u8>,
    sent: usize,
    unconfirmed: u64,
    started: Option<Instant>,
}

/// The beginning of a picture from the friend.
struct Incoming {
    bytes: Vec<u8>,
    at: Instant,
}

#[derive(Default)]
pub(super) struct Sharing {
    local: Stream,
    remote: Stream,
    sent: Budget,
    received: Budget,
    pictures: Budget,
    outgoing: Option<Outgoing>,
    piece_at: Option<Instant>,
    pace: Pace,
    incoming: Option<Incoming>,
    /// Pieces that can still arrive for views the local user has left.
    late: u64,
}

/// What a packet from the friend changed.
pub(super) enum Update {
    Ignored,
    Control(Screen),
    Piece(View),
    Picture(View, Vec<u8>),
    /// Time from the first piece to the confirmation of the last.
    Sent(Duration),
}

impl Sharing {
    pub(super) fn receive(&mut self, packet: Screen, now: Instant) -> io::Result<Update> {
        // A stop and a watch can cross on the two halves of the stream.
        // Old grants cannot affect the next source or a subsequent watch.
        match packet {
            Screen::Watch(v) | Screen::Leave(v) | Screen::Next(v) | Screen::Got(v)
                if v.share < self.local.share
                    || (v.share == self.local.share && !self.local.open) =>
            {
                return Ok(Update::Ignored);
            }
            Screen::Piece { view: v, .. } | Screen::Sound(v, _)
                if v.share == self.remote.share
                    && v.watch != 0
                    && (v.watch < self.remote.watch
                        || (v.watch == self.remote.watch && !self.remote.watching)) =>
            {
                if matches!(packet, Screen::Piece { .. }) {
                    self.late = self.late.checked_sub(1).ok_or_else(invalid)?;
                }
                return Ok(Update::Ignored);
            }
            Screen::Piece { view, last, bytes } => return self.collect(view, last, bytes, now),
            Screen::Got(view) => return self.confirm(view, now),
            _ => {}
        }
        Ok(if self.apply(&packet, now, false)? {
            Update::Control(packet)
        } else {
            Update::Ignored
        })
    }

    pub(super) fn admit_playback(&mut self, now: Instant) -> bool {
        self.remote.sound.take(now, FRAME, BURST)
    }

    fn collect(
        &mut self,
        view: View,
        last: bool,
        bytes: Vec<u8>,
        now: Instant,
    ) -> io::Result<Update> {
        if !self.remote.matches(view) || !self.remote.requested {
            return Err(invalid());
        }
        // The stream is ordered, so nothing of an earlier view can follow.
        self.late = 0;
        let mut picture = self.incoming.take().map_or_else(Vec::new, |p| p.bytes);
        if picture.len() + bytes.len() > MAX_PICTURE {
            return Err(invalid());
        }
        picture.extend_from_slice(&bytes);
        if last {
            self.remote.requested = false;
            return Ok(Update::Picture(view, picture));
        }
        self.incoming = Some(Incoming {
            bytes: picture,
            at: now,
        });
        Ok(Update::Piece(view))
    }

    fn confirm(&mut self, view: View, now: Instant) -> io::Result<Update> {
        if !self.local.matches(view) {
            // The viewer confirms nothing after leaving, and Leave comes first.
            return Err(invalid());
        }
        let picture = self.outgoing.as_mut().ok_or_else(invalid)?;
        picture.unconfirmed = picture.unconfirmed.checked_sub(1).ok_or_else(invalid)?;
        self.pace.confirmed(now);
        let (Some(started), 0) = (picture.started, picture.unconfirmed) else {
            return Ok(Update::Ignored);
        };
        if picture.sent < picture.bytes.len() {
            return Ok(Update::Ignored);
        }
        self.outgoing = None;
        Ok(Update::Sent(now.saturating_duration_since(started)))
    }

    /// Returns false if the packet has to wait or is no longer needed.
    fn apply(&mut self, packet: &Screen, now: Instant, sending: bool) -> io::Result<bool> {
        use Screen::*;
        let (source, viewed, controls, burst) = if sending {
            let burst = CONTROL_BURST;
            (&mut self.local, &mut self.remote, &mut self.sent, burst)
        } else {
            let burst = CONTROL_ARRIVAL;
            (&mut self.remote, &mut self.local, &mut self.received, burst)
        };
        match *packet {
            // Only `queue`, `next_piece` and `receive` handle pictures.
            Piece { .. } | Got(_) => return Err(invalid()),
            Sound(view, _) => {
                if !source.matches(view) || !source.audio {
                    return Err(invalid());
                }
                // Incoming sound is charged only if it can still be played.
                return Ok(!sending || source.sound.take(now, FRAME, BURST));
            }
            Next(view) => {
                // The viewer confirms every piece before asking for more.
                let busy = !sending && self.outgoing.is_some();
                if !viewed.matches(view) || viewed.requested || busy {
                    return Err(invalid());
                }
                viewed.requested = true;
                return Ok(true);
            }
            // Closing a stream or withdrawing consent must always be possible.
            Offer { .. } | Watch(_) if !controls.take(now, CONTROL_INTERVAL, burst) => {
                return if sending { Ok(false) } else { Err(invalid()) };
            }
            Offer { share, audio } => source.offer(share, audio)?,
            Stop { share } if source.open && source.share == share => {
                source.leave();
                source.open = false;
            }
            Watch(view) => viewed.watch(view)?,
            Leave(view) if viewed.matches(view) => {
                if sending && viewed.requested {
                    self.late += Session::CALL_FILE_CHUNKS;
                }
                viewed.leave();
            }
            _ => return Err(invalid()),
        }
        // A picture never outlives the view it was requested for.
        if !self.local.watching {
            self.outgoing = None;
            self.pace.forget();
        }
        if !self.remote.watching {
            self.incoming = None;
        }
        if !self.remote.open {
            self.late = 0;
        }
        Ok(true)
    }

    fn queue(&mut self, view: View, bytes: Vec<u8>, now: Instant) -> io::Result<bool> {
        if !self.local.matches(view)
            || !self.local.requested
            || !(1..=MAX_PICTURE).contains(&bytes.len())
        {
            return Err(denied());
        }
        if !self.pictures.take(now, PICTURE_INTERVAL, PICTURE_INTERVAL) {
            return Ok(false);
        }
        self.local.requested = false;
        self.outgoing = Some(Outgoing {
            view,
            bytes,
            sent: 0,
            unconfirmed: 0,
            started: None,
        });
        Ok(true)
    }

    pub(super) fn bulk(&self) -> Bulk {
        let picture = self.outgoing.as_ref();
        Bulk::sender(
            picture.is_some_and(|p| p.sent < p.bytes.len()),
            self.piece_at,
            &self.pace,
        )
    }

    fn next_piece(&mut self, uplink: Bulk, now: Instant) -> Option<Screen> {
        let picture = self.outgoing.as_mut()?;
        let left = &picture.bytes[picture.sent..];
        if left.is_empty()
            || !uplink.admits(picture.unconfirmed, self.piece_at, now)
            || !self.pace.has_room(picture.unconfirmed, self.piece_at, now)
        {
            return None;
        }
        let bytes = left[..left.len().min(PIECE_BYTES)].to_vec();
        picture.sent += bytes.len();
        picture.unconfirmed += 1;
        picture.started.get_or_insert(now);
        self.piece_at = Some(now);
        self.pace.sent(picture.unconfirmed, now);
        Some(Screen::Piece {
            view: picture.view,
            last: picture.sent == picture.bytes.len(),
            bytes,
        })
    }

    fn stalled(&self, now: Instant) -> bool {
        self.incoming
            .as_ref()
            .is_some_and(|p| now.saturating_duration_since(p.at) >= SILENCE_LIMIT)
    }
}

impl Call {
    fn sharing(&mut self, now: Instant) -> io::Result<&mut Sharing> {
        if self.phase != Phase::Active || self.closing || now >= self.deadline {
            return Err(denied());
        }
        Ok(&mut self.sharing)
    }
}

impl Session {
    /// This capability is negotiated only inside the confirmed profile channel.
    pub fn supports_screen(&self) -> bool {
        self.link
            .as_ref()
            .is_some_and(|link| link.protocol >= crate::tls::Protocol::Screen)
    }

    fn shared(&mut self, id: CallId) -> io::Result<(u128, &mut Sharing)> {
        if !self.supports_screen() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let call = self.calls()?.active(id)?;
        Ok((call.wire, call.sharing(Instant::now())?))
    }

    /// The caller starts share IDs at one per call and watch IDs at one per
    /// share. Returns false for a rate-limited packet. Retry an offer or a
    /// watch later. Discard a sound block and supply fresh input. Stop, Leave
    /// and Next are never limited. Use `picture` for pictures.
    pub fn screen(&mut self, id: CallId, packet: Screen, until: Instant) -> io::Result<bool> {
        if !self.supports_screen() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let timed = self.timed_audio();
        let now = Instant::now();
        let call = self.calls()?.active(id)?;
        let wire = call.wire;
        if !call
            .sharing(now)?
            .apply(&packet, now, true)
            .map_err(|_| denied())?
        {
            return Ok(false);
        }
        let packet = match packet {
            Screen::Sound(view, samples) => {
                let Some(audio) =
                    call.audio_packet(super::Track::Screen(view), samples, now, timed)
                else {
                    return Ok(false);
                };
                audio
            }
            packet => Packet::Screen(packet),
        };
        self.voice_packet(wire, packet, until)?;
        Ok(true)
    }

    /// Accept the one picture that the viewer asked for. Returns false before
    /// `PICTURE_INTERVAL` has passed. `advance_picture` sends it.
    pub fn picture(&mut self, id: CallId, view: View, bytes: Vec<u8>) -> io::Result<bool> {
        self.shared(id)?.1.queue(view, bytes, Instant::now())
    }

    /// Send the next piece once the uplink has room. Call this on every turn
    /// of the worker, after the voice of that turn. Does nothing without a
    /// picture or after the call has ended.
    pub fn advance_picture(&mut self, id: CallId, until: Instant) -> io::Result<()> {
        let uplink = self.uplink();
        let Ok((wire, sharing)) = self.shared(id) else {
            return Ok(());
        };
        match sharing.next_piece(uplink, Instant::now()) {
            Some(piece) => self.voice_packet(wire, Packet::Screen(piece), until),
            None => Ok(()),
        }
    }

    /// The friend stopped in the middle of a picture. Leave the view.
    pub fn picture_stalled(&mut self, id: CallId) -> bool {
        self.shared(id)
            .is_ok_and(|(_, sharing)| sharing.stalled(Instant::now()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Screen::*;

    const V: View = View { share: 1, watch: 1 };

    fn offer(share: u32, audio: bool) -> Screen {
        Offer { share, audio }
    }
    fn piece(view: View, last: bool) -> Screen {
        Piece {
            view,
            last,
            bytes: vec![1; PIECE_BYTES],
        }
    }
    fn ignored(update: io::Result<Update>) -> bool {
        matches!(update, Ok(Update::Ignored))
    }
    fn changed(update: io::Result<Update>) -> bool {
        matches!(update, Ok(Update::Control(_)))
    }
    /// The friend shares, and the local user starts to watch.
    fn watching(now: Instant) -> Sharing {
        let mut state = Sharing::default();
        assert!(changed(state.receive(offer(1, true), now)));
        assert!(state.apply(&Watch(V), now, true).unwrap());
        state
    }
    /// The local user shares, and the friend starts to watch.
    fn watched(now: Instant) -> Sharing {
        let mut state = Sharing::default();
        assert!(state.apply(&offer(1, false), now, true).unwrap());
        assert!(changed(state.receive(Watch(V), now)));
        state
    }

    #[test]
    fn timed_sound_requires_a_live_view_and_does_not_delay_stop() {
        use crate::voice::{CallEvent, Calls, Track};
        let now = Instant::now();
        let mut calls = Calls::new(crate::Role::Client);
        let (wire, id) = calls.begin(now).unwrap();
        calls.receive(wire, Packet::Answer, now).unwrap();
        calls.active(id).unwrap().sharing = watching(now);
        calls
            .receive(
                wire,
                Packet::TimedPulse {
                    elapsed_ms: 0,
                    heard_ms: 0,
                    pause: false,
                    paused: false,
                },
                now,
            )
            .unwrap();
        let audio = |elapsed_ms| Packet::Timed {
            elapsed_ms,
            track: Track::Screen(V),
            samples: Box::new([1; damson_core::voice::SAMPLES]),
        };
        let at = now + Duration::from_secs(2);
        // Old sound must leave room for the fresh blocks in the same burst.
        for n in 1..=30 {
            assert!(matches!(
                calls.receive(wire, audio(20 * n), at),
                Ok((CallEvent::Ignored, None))
            ));
        }
        assert!(matches!(
            calls.receive(wire, audio(1990), at),
            Ok((CallEvent::Screen(_, Sound(..)), None))
        ));
        // The live burst still has the same limit as voice.
        for n in 1..=20 {
            let (event, _) = calls.receive(wire, audio(1990), at).unwrap();
            assert_eq!(matches!(event, CallEvent::Screen(_, Sound(..))), n < 20);
        }
        let stop = Packet::Screen(Stop { share: 1 });
        assert!(matches!(
            calls.receive(wire, stop, at),
            Ok((CallEvent::Screen(_, Stop { .. }), None))
        ));
        // A block for the previous view can already be in flight.
        assert!(matches!(
            calls.receive(wire, audio(2000), at),
            Ok((CallEvent::Ignored, None))
        ));
        let ungranted = Packet::Timed {
            elapsed_ms: 2000,
            track: Track::Screen(View { share: 1, watch: 2 }),
            samples: Box::new([1; damson_core::voice::SAMPLES]),
        };
        assert!(calls.receive(wire, ungranted, at).is_err());
    }
    #[test]
    fn new_source_and_new_view_each_require_fresh_consent() {
        let now = Instant::now();
        let mut state = Sharing::default();
        let sound = || Sound(V, Box::new([1; damson_core::voice::SAMPLES]));
        assert!(state.queue(V, vec![1], now).is_err());
        assert!(state.apply(&offer(1, false), now, true).unwrap());
        assert!(state.queue(V, vec![1], now).is_err());
        assert!(changed(state.receive(Watch(V), now)));
        assert!(state.apply(&sound(), now, true).is_err());
        assert!(state.queue(V, vec![1], now).unwrap());
        assert!(state.queue(V, vec![1], now + PICTURE_INTERVAL).is_err());
        assert!(state.next_piece(state.bulk(), now).is_some());
        assert!(matches!(state.receive(Got(V), now), Ok(Update::Sent(_))));
        assert!(changed(state.receive(Next(V), now)));
        assert!(!state.queue(V, vec![1], now).unwrap());
        assert!(state.queue(V, vec![1], now + PICTURE_INTERVAL).unwrap());
        assert!(changed(state.receive(Leave(V), now)));
        assert!(state.next_piece(state.bulk(), now).is_none());
        assert!(state.receive(Watch(V), now).is_err());
        let again = View { share: 1, watch: 2 };
        assert!(changed(state.receive(Watch(again), now)));
        assert!(state.queue(V, vec![1], now).is_err());
        assert!(state.apply(&Stop { share: 1 }, now, true).unwrap());
        assert!(state.apply(&offer(2, true), now, true).unwrap());
        for old in [Watch(again), Next(V), Got(again), Leave(again)] {
            assert!(ignored(state.receive(old, now)));
        }
        assert!(state.queue(again, vec![1], now).is_err());
        let fresh = View { share: 2, watch: 1 };
        assert!(state.queue(fresh, vec![1], now).is_err());
        assert!(changed(state.receive(Watch(fresh), now)));
        let later = now + 2 * PICTURE_INTERVAL;
        assert!(state.queue(fresh, vec![1], later).unwrap());
    }

    #[test]
    fn a_remote_offer_cannot_grant_itself_access_or_force_more_pictures() {
        let now = Instant::now();
        let mut state = Sharing::default();
        assert!(changed(state.receive(offer(1, true), now)));
        assert!(state.receive(Watch(V), now).is_err());
        assert!(state.receive(piece(V, true), now).is_err());

        let mut state = watching(now);
        let whole = state.receive(piece(V, true), now);
        assert!(matches!(whole, Ok(Update::Picture(_, bytes)) if bytes.len() == PIECE_BYTES));
        assert!(state.receive(piece(V, true), now).is_err());
        assert!(state.apply(&Next(V), now, true).unwrap());
        assert!(state.apply(&Next(V), now, true).is_err());
        assert!(changed(state.receive(Stop { share: 1 }, now)));
        assert!(state.receive(piece(V, true), now).is_err());
    }

    #[test]
    fn a_picture_arrives_whole_with_few_pieces_on_the_way() {
        let mut now = Instant::now();
        let (mut mine, mut theirs) = (watched(now), watching(now));
        mine.pace = Pace::known();
        for size in [1, PIECE_BYTES, PIECE_BYTES + 1, MAX_PICTURE] {
            let bytes: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            now += PICTURE_INTERVAL;
            assert!(mine.queue(V, bytes.clone(), now).unwrap());
            let start = now;
            let mut way = vec![];
            let mut count = 0;
            let arrived = 'picture: loop {
                while let Some(piece) = mine.next_piece(mine.bulk(), now) {
                    assert!(mine.next_piece(mine.bulk(), now).is_none(), "no pause");
                    way.push(piece);
                    count += 1;
                    now += Session::CALL_FILE_INTERVAL;
                }
                assert_eq!(
                    way.len(),
                    2.min(size.div_ceil(PIECE_BYTES) - count + way.len())
                );
                match theirs.receive(way.remove(0), now).unwrap() {
                    Update::Piece(view) => {
                        assert!(view == V && ignored(mine.receive(Got(view), now)));
                    }
                    Update::Picture(_, bytes) => break 'picture bytes,
                    _ => panic!("no piece"),
                }
            };
            assert!(arrived == bytes && way.is_empty());
            assert_eq!(count, size.div_ceil(PIECE_BYTES));
            // Only the confirmation of the last piece completes the picture.
            assert!(mine.receive(Next(V), now).is_err());
            let sent = mine.receive(Got(V), now);
            assert!(matches!(sent, Ok(Update::Sent(took)) if took == now - start));
            assert!(mine.receive(Got(V), now).is_err());
            assert!(theirs.apply(&Next(V), now, true).unwrap());
            assert!(changed(mine.receive(Next(V), now)));
        }
    }

    #[test]
    fn a_picture_ends_with_its_view_and_is_confirmed_piece_by_piece() {
        let now = Instant::now();
        let later = now + PICTURE_INTERVAL;
        for end in [Leave(V), Stop { share: 1 }] {
            let mut state = watched(now);
            assert!(state.queue(V, vec![1; MAX_PICTURE], now).unwrap());
            assert!(state.next_piece(state.bulk(), now).is_some());
            assert!(ignored(state.receive(Got(V), now)));
            if matches!(end, Leave(_)) {
                assert!(changed(state.receive(end, now)));
            } else {
                assert!(state.apply(&end, now, true).unwrap());
            }
            assert!(state.next_piece(state.bulk(), later).is_none());
        }
        let mut state = watched(now);
        assert!(state.queue(V, vec![1; MAX_PICTURE], now).unwrap());
        assert!(state.receive(Got(V), now).is_err(), "nothing was sent");
        let mut state = watched(now);
        assert!(state.queue(V, vec![1; MAX_PICTURE], now).unwrap());
        assert!(state.next_piece(state.bulk(), now).is_some());
        assert!(ignored(state.receive(Got(V), now)));
        assert!(state.receive(Got(V), now).is_err(), "one piece was sent");
    }

    #[test]
    fn pieces_of_an_earlier_view_do_not_slow_down_the_next_one() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut state = watched(start);
        state.pace = Pace::known();
        let pause = |state: &Sharing| state.bulk().pause.unwrap().as_millis();
        assert!(state.queue(V, vec![1; MAX_PICTURE], start).unwrap());
        assert_eq!(pause(&state), 40);
        assert!(state.next_piece(state.bulk(), start).is_some());
        assert!(ignored(state.receive(Got(V), at(20))));
        assert_eq!(pause(&state), 35);
        // The viewer leaves while the second piece is on its way.
        assert!(state.next_piece(state.bulk(), at(40)).is_some());
        assert!(changed(state.receive(Leave(V), at(50))));
        let again = View { share: 1, watch: 2 };
        assert!(changed(state.receive(Watch(again), at(9000))));
        assert!(state.queue(again, vec![1; MAX_PICTURE], at(9000)).unwrap());
        assert!(state.next_piece(state.bulk(), at(9000)).is_some());
        assert!(ignored(state.receive(Got(again), at(9020))));
        assert_eq!(pause(&state), 30);
    }

    #[test]
    fn a_picture_waits_while_the_line_has_a_queue() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut state = watched(start);
        state.pace = Pace::known();
        assert!(state.queue(V, vec![1; MAX_PICTURE], start).unwrap());
        let next = |state: &mut Sharing, ms| state.next_piece(state.bulk(), at(ms)).is_some();
        assert!(next(&mut state, 0));
        assert!(ignored(state.receive(Got(V), at(50))));
        assert!(next(&mut state, 50));
        assert!(ignored(state.receive(Got(V), at(250))));
        assert!(next(&mut state, 250));
        assert!(!next(&mut state, 5000), "one piece at a time");
        assert!(ignored(state.receive(Got(V), at(550))));
        // The second late confirmation asks for a pause of 750 ms.
        assert!(!next(&mut state, 999) && next(&mut state, 1000));
    }

    #[test]
    fn a_picture_that_never_ends_is_refused_and_a_stalled_one_expires() {
        let now = Instant::now();
        let mut state = watching(now);
        assert!(!state.stalled(now + 2 * SILENCE_LIMIT), "nothing has begun");
        for _ in 0..MAX_PICTURE / PIECE_BYTES {
            assert!(matches!(
                state.receive(piece(V, false), now),
                Ok(Update::Piece(_))
            ));
        }
        let limit = now + SILENCE_LIMIT;
        assert!(!state.stalled(limit - FRAME) && state.stalled(limit));
        assert!(state.receive(piece(V, true), now).is_err());

        let mut state = watching(now);
        assert!(state.receive(piece(V, false), now).is_ok());
        assert!(state.receive(piece(V, false), now + SILENCE_LIMIT).is_ok());
        assert!(!state.stalled(limit), "it goes on");
        assert!(state.apply(&Leave(V), limit, true).unwrap());
        assert!(!state.stalled(limit + SILENCE_LIMIT));
    }

    #[test]
    fn after_leaving_only_pieces_already_on_the_way_are_accepted() {
        let now = Instant::now();
        // Whether a picture was due, and the pieces that can still arrive.
        for (due, count) in [(true, 2), (false, 0)] {
            let mut state = watching(now);
            if !due {
                assert!(state.receive(piece(V, true), now).is_ok());
            }
            assert!(state.apply(&Leave(V), now, true).unwrap());
            let again = View { share: 1, watch: 2 };
            assert!(state.apply(&Watch(again), now, true).unwrap());
            for _ in 0..count {
                assert!(ignored(state.receive(piece(V, false), now)));
            }
            assert!(state.receive(piece(V, false), now).is_err());
        }
        // The first piece of a new view ends the time for old ones.
        let mut state = watching(now);
        assert!(state.apply(&Leave(V), now, true).unwrap());
        let again = View { share: 1, watch: 2 };
        assert!(state.apply(&Watch(again), now, true).unwrap());
        assert!(state.receive(piece(again, false), now).is_ok());
        assert!(state.receive(piece(V, false), now).is_err());
    }

    #[test]
    fn a_throttled_watch_waits_while_leave_and_stop_always_work() {
        let now = Instant::now();
        let (mut mine, mut theirs) = (Sharing::default(), Sharing::default());
        assert!(theirs.apply(&offer(1, false), now, true).unwrap());
        assert!(changed(mine.receive(offer(1, false), now)));
        let view = |watch| View { share: 1, watch };
        for n in 1..=12 {
            assert!(mine.apply(&Watch(view(n)), now, true).unwrap());
            assert!(mine.apply(&Leave(view(n)), now, true).unwrap());
        }
        assert!(!mine.apply(&Watch(view(13)), now, true).unwrap());
        assert!(mine.apply(&Leave(view(13)), now, true).is_err());
        let later = now + CONTROL_INTERVAL;
        assert!(mine.apply(&Watch(view(13)), later, true).unwrap());
        assert!(!mine.apply(&Watch(view(13)), later, true).unwrap());
        assert!(mine.apply(&Leave(view(13)), later, true).unwrap());

        // A silence that the call survives can bring this many at once.
        let most = (CONTROL_ARRIVAL.as_millis() / CONTROL_INTERVAL.as_millis()) as u32;
        assert_eq!(most, 36);
        for n in 1..=most {
            assert!(changed(theirs.receive(Watch(view(n)), now)));
            assert!(changed(theirs.receive(Leave(view(n)), now)));
        }
        assert!(theirs.receive(Watch(view(most + 1)), now).is_err());
        assert!(theirs.apply(&Stop { share: 1 }, now, true).unwrap());
    }
}
