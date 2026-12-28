//! A call belongs only to its authenticated connection. No invitation, sample
//! or call state goes to disk or to an offline retry queue.
mod screen;
mod timing;
use super::{Frame, Role, Session};
use damson_core::voice::screen::{Screen, View};
use damson_core::voice::{Packet, Samples, Track};
pub use screen::PICTURE_INTERVAL;
use screen::Update;
use std::io;
use std::time::{Duration, Instant};
use timing::Timing;
const LIVE_WAIT: Duration = Duration::from_secs(30);
// The recipient's ring begins after transmission. Allow the answer and
// the following start to travel without extending the local answer button.
const TRAVEL: Duration = Duration::from_secs(5);
const REFRESH: Duration = Duration::from_millis(250);
const LEGACY_REFRESH: Duration = Duration::from_secs(1);
pub const SILENCE_LIMIT: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CallId(u128);
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replay_and_cross_direction_offer_are_refused() {
        let mut v = Calls::new(Role::Client);
        let now = Instant::now();
        assert!(v.receive(1, Packet::Ring, now).is_err());
        assert!(v.receive(4, Packet::Ring, now).is_err());
        assert!(matches!(
            v.receive(2, Packet::Ring, now),
            Ok((CallEvent::Incoming(_), None))
        ));
        assert!(v.receive(2, Packet::Ring, now).is_err());
        assert!(matches!(
            v.receive(2, Packet::End, now),
            Ok((CallEvent::Ended(_), Some(Packet::Ended)))
        ));
        assert!(v.receive(2, Packet::Ring, now).is_err());
    }
    #[test]
    fn only_admitted_rings_count_toward_the_rolling_window() {
        let mut v = Calls::new(Role::Client);
        let start = Instant::now();
        for (i, seconds) in [0, 1, 2, 3, 29, 30, 30, 31].into_iter().enumerate() {
            let at = start + Duration::from_secs(seconds);
            let wire = 2 * (i as u128 + 1);
            let reply = v.receive(wire, Packet::Ring, at).unwrap();
            if i == 4 || i == 6 {
                assert!(matches!(reply, (CallEvent::Ignored, Some(Packet::End))));
                v.receive(wire, Packet::Ended, at).unwrap();
            } else {
                assert!(matches!(reply, (CallEvent::Incoming(_), None)));
                v.receive(wire, Packet::End, at).unwrap();
            }
        }
    }
    #[test]
    fn late_answer_is_ended_instead_of_starting_the_microphone() {
        let mut v = Calls::new(Role::Server);
        let now = Instant::now();
        let (wire, id) = v.begin(now).unwrap();
        assert!(
            matches!(v.receive(wire,Packet::Answer,now+LIVE_WAIT+TRAVEL),Ok((CallEvent::NoAnswer(i),Some(Packet::End))) if i==id)
        );
        assert!(v.active(id).is_err());
    }
    #[test]
    fn ring_and_answer_have_separate_travel_allowances() {
        let mut v = Calls::new(Role::Client);
        let now = Instant::now();
        let (wire, id) = v.begin(now).unwrap();
        assert!(
            matches!(v.receive(wire,Packet::Answer,now+LIVE_WAIT+FRAME),Ok((CallEvent::Connected(token),Some(Packet::Start))) if token==id)
        );
        let next = now + LIVE_WAIT + 2 * FRAME;
        assert!(
            matches!(v.receive(wire,Packet::Pulse,next),Ok((CallEvent::Pulse(_,when),None)) if when==next+SILENCE_LIMIT)
        );
        assert!(matches!(
            v.receive(wire, Packet::Pulse, next + SILENCE_LIMIT),
            Ok((CallEvent::Ignored, None))
        ));
        assert_eq!(v.active(id).unwrap().deadline, next + SILENCE_LIMIT);
        assert!(v.receive(wire, Packet::NoAnswer, next).is_err());
    }
    #[test]
    fn delayed_confirmations_use_bounded_space_and_cannot_end_the_next_call() {
        let mut v = Calls::new(Role::Client);
        let now = Instant::now();
        let mut earlier = vec![];
        for _ in 0..3 {
            let (wire, id) = v.begin(now).unwrap();
            assert!(v.receive(wire, Packet::Pulse, now).is_err());
            v.active(id).unwrap().close();
            earlier.push(wire);
        }
        assert!(matches!(v.begin(now),Err(e) if e.kind()==io::ErrorKind::WouldBlock));
        assert!(matches!(
            v.receive(earlier[1], Packet::Ended, now),
            Ok((CallEvent::Ignored, None))
        ));
        let (wire, id) = v.begin(now).unwrap();
        for old in [earlier[0], earlier[2]] {
            assert!(matches!(
                v.receive(old, Packet::End, now),
                Ok((CallEvent::Ignored, Some(Packet::Ended)))
            ));
            assert!(matches!(
                v.receive(old, Packet::Ended, now),
                Ok((CallEvent::Ignored, None))
            ));
        }
        assert!(
            matches!(v.receive(wire,Packet::NoAnswer,now),Ok((CallEvent::NoAnswer(token),Some(Packet::Ended))) if token==id)
        );
        assert!(v.active(id).is_err());
    }
    #[test]
    fn discarded_audio_still_checks_sequence_and_permission() {
        let mut calls = Calls::new(Role::Client);
        let start = Instant::now();
        let (wire, id) = calls.begin(start).unwrap();
        calls.receive(wire, Packet::Answer, start).unwrap();
        let ms = Duration::from_millis;
        let block = |elapsed_ms, track| Packet::Timed {
            elapsed_ms,
            track,
            samples: Box::new([1; damson_core::voice::SAMPLES]),
        };
        calls
            .receive(
                wire,
                Packet::TimedPulse {
                    elapsed_ms: 0,
                    heard_ms: 0,
                    pause: false,
                    paused: false,
                },
                start,
            )
            .unwrap();
        let now = start + ms(3450);
        for n in 0..100 {
            let p = block(20 * n as u64, Track::Voice(n));
            assert!(matches!(
                calls.receive(wire, p, now),
                Ok((CallEvent::Ignored, None))
            ));
        }
        let stale = block(2000, Track::Voice(101));
        assert!(calls.receive(wire, stale, now).is_err());
        let forbidden = block(2000, Track::Screen(View { share: 1, watch: 1 }));
        assert!(calls.receive(wire, forbidden, now).is_err());
        let fresh = block(3430, Track::Voice(100));
        assert!(matches!(
            calls.receive(wire, fresh, now),
            Ok((CallEvent::Playback(..), None))
        ));
        let call = calls.active(id).unwrap();
        assert_eq!(call.deadline, start + SILENCE_LIMIT);
        let expired = block(6000, Track::Voice(101));
        assert!(matches!(
            calls.receive(wire, expired, start + SILENCE_LIMIT),
            Ok((CallEvent::Ignored, None))
        ));
    }
    #[test]
    fn first_pulse_can_take_a_full_round_trip() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut call = Call::new(1, Phase::Answering, start).unwrap();
        call.activate(start);
        for n in 1..=4 {
            call.timing.pulse(start + ms(n * 250));
            assert!(call.can_send_audio(start + ms(n * 250), true));
        }
        assert!(call.can_send_audio(start + ms(1499), false));
        assert!(!call.can_send_audio(start + ms(1500), false));
        assert!(!call.can_send_audio(start + ms(1500), true));

        let mut calls = Calls::new(Role::Client);
        let (wire, id) = calls.begin(start).unwrap();
        calls.receive(wire, Packet::Answer, start).unwrap();
        calls.active(id).unwrap().timing.pulse(start + ms(250));
        let peer = Packet::TimedPulse {
            elapsed_ms: 750,
            heard_ms: 250,
            pause: false,
            paused: false,
        };
        calls.receive(wire, peer, start + ms(1050)).unwrap();
        let call = calls.active(id).unwrap();
        assert!(call.can_send_audio(start + ms(1549), true));
        assert!(!call.can_send_audio(start + ms(1550), true));
    }
    #[test]
    fn incoming_burst_is_bounded_and_new_media_recovers() {
        let now = Instant::now();
        let mut c = Call::new(1, Phase::Active, now).unwrap();
        let samples = || Box::new([0; damson_core::voice::SAMPLES]);
        for n in 0..22 {
            let event = c.audio(n, samples(), now, false).unwrap();
            assert_eq!(matches!(event, CallEvent::Playback(..)), n < 20);
        }
        assert!(matches!(
            c.audio(22, samples(), now + FRAME, false),
            Ok(CallEvent::Playback(..))
        ));
        assert!(c.audio(22, samples(), now + FRAME, false).is_err());
    }
}
impl CallId {
    fn new() -> io::Result<Self> {
        let mut bytes = [0; 16];
        aws_lc_rs::rand::fill(&mut bytes).map_err(|_| io::ErrorKind::Other)?;
        Ok(Self(u128::from_be_bytes(bytes)))
    }
}
#[derive(Eq, PartialEq)]
pub enum CallEvent {
    Incoming(CallId),
    Crossed(CallId),
    Connected(CallId),
    Ended(CallId),
    NoAnswer(CallId),
    Pulse(CallId, Instant),
    Playback(CallId, Samples),
    Screen(CallId, Screen),
    Picture(CallId, View, Vec<u8>),
    /// The viewer has the whole picture. Time since its first piece was sent.
    PictureSent(CallId, Duration),
    Ignored,
}
impl std::fmt::Debug for CallEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CallEvent")
    }
}
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Controls {
    muted: bool,
    deafened: bool,
}
impl Controls {
    pub fn muted(self) -> bool {
        self.muted || self.deafened
    }
    pub fn deafened(self) -> bool {
        self.deafened
    }
    pub fn mute(&mut self, muted: bool) {
        if !self.deafened {
            self.muted = muted
        }
    }
    pub fn deafen(&mut self, deafened: bool) {
        self.deafened = deafened;
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Offering,
    Ringing,
    Answering,
    Active,
}
struct Call {
    token: CallId,
    wire: u128,
    phase: Phase,
    closing: bool,
    deadline: Instant,
    refresh: Instant,
    settings: Controls,
    sharing: screen::Sharing,
    timing: Timing,
    sent: u32,
    received: u32,
    credit: Duration,
    last: Instant,
}
fn denied() -> io::Error {
    io::ErrorKind::InvalidInput.into()
}
fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
const BURST: Duration = Duration::from_millis(400);
const FRAME: Duration = Duration::from_millis(20);
impl Call {
    fn new(wire: u128, phase: Phase, now: Instant) -> io::Result<Self> {
        Ok(Self {
            wire,
            token: CallId::new()?,
            phase,
            closing: false,
            deadline: now + LIVE_WAIT,
            refresh: now + REFRESH,
            settings: Controls::default(),
            sharing: screen::Sharing::default(),
            timing: Timing::new(now),
            sent: 0,
            received: 0,
            credit: BURST,
            last: now,
        })
    }
    fn close(&mut self) {
        self.closing = true;
    }
    fn answer(&mut self, now: Instant) {
        self.phase = Phase::Answering;
        self.deadline = now + 2 * TRAVEL;
        // Include any delay to `Start` when measuring the age of the first
        // pulse and the speech queued behind it.
        self.timing = Timing::new(now);
    }
    fn activate(&mut self, now: Instant) {
        self.timing.connected(now);
        self.phase = Phase::Active;
        self.deadline = now + SILENCE_LIMIT;
        self.refresh = now + REFRESH;
    }
    // Bound the speech queued ahead of control packets while the return
    // path is down. Pulses and hangup remain available throughout recovery.
    fn can_send_audio(&self, now: Instant, timed: bool) -> bool {
        let remaining = self.deadline.saturating_duration_since(now);
        if !timed {
            return remaining > SILENCE_LIMIT - (LEGACY_REFRESH + REFRESH * 2);
        }
        remaining > SILENCE_LIMIT - self.timing.grace() && !self.timing.paused(now)
    }
    fn audio_packet(
        &mut self,
        track: Track,
        samples: Samples,
        now: Instant,
        timed: bool,
    ) -> Option<Packet> {
        if !self.can_send_audio(now, timed) {
            return None;
        }
        if timed {
            return Some(Packet::Timed {
                elapsed_ms: self.timing.stamp(now),
                track,
                samples,
            });
        }
        Some(match track {
            Track::Voice(sequence) => Packet::Audio { sequence, samples },
            Track::Screen(view) => Packet::Screen(Screen::Sound(view, samples)),
        })
    }
    fn audio(
        &mut self,
        sequence: u32,
        samples: Samples,
        now: Instant,
        late: bool,
    ) -> io::Result<CallEvent> {
        if self.phase != Phase::Active || sequence != self.received {
            return Err(invalid());
        }
        self.received = self.received.checked_add(1).ok_or_else(invalid)?;
        self.credit = self
            .credit
            .saturating_add(now.saturating_duration_since(self.last))
            .min(BURST);
        self.last = now;
        if self.closing
            || now >= self.deadline
            || late
            || self.settings.deafened()
            || self.credit < FRAME
        {
            return Ok(CallEvent::Ignored);
        }
        self.credit -= FRAME;
        Ok(CallEvent::Playback(self.token, samples))
    }
}
/// Incoming ring times for a single friendship. Keep them in memory across
/// reconnects without carrying over the previous session's call state.
#[derive(Default)]
pub struct RingHistory {
    recent: std::collections::VecDeque<Instant>,
}

impl RingHistory {
    fn admit(&mut self, now: Instant) -> bool {
        const LIMIT: usize = 4;
        const WINDOW: Duration = Duration::from_secs(30);
        self.recent
            .retain(|&at| now.saturating_duration_since(at) < WINDOW);
        if self.recent.len() >= LIMIT {
            return false;
        }
        self.recent.push_back(now);
        true
    }
}

// A crossed offer can be refused without confusing its Ended response
// with the user's own cancellation. Each side can have one outstanding offer.
pub(super) struct Calls {
    // Two extra slots accept the last in-flight packets and acknowledgments
    // of ended calls. A delayed acknowledgment cannot suspend chat.
    slots: [Option<Call>; 4],
    next: [u128; 2],
    rings: RingHistory,
}
impl Calls {
    pub(super) fn new(role: Role) -> Self {
        Self {
            slots: [None, None, None, None],
            next: if matches!(role, Role::Client) {
                [1, 2]
            } else {
                [2, 1]
            },
            rings: Default::default(),
        }
    }
    // Bound the file backlog ahead of the first audio frame as soon as the
    // local user calls or answers. An incoming ring alone leaves uploads unchanged.
    pub(super) fn should_pace_files(&self) -> bool {
        self.slots
            .iter()
            .flatten()
            .any(|c| !c.closing && c.phase != Phase::Ringing)
    }
    pub(super) fn bulk(&self) -> crate::Bulk {
        let live = self.slots.iter().flatten().filter(|c| !c.closing);
        live.map(|c| c.sharing.bulk())
            .fold(Default::default(), crate::Bulk::join)
    }
    fn active(&mut self, id: CallId) -> io::Result<&mut Call> {
        self.slots
            .iter_mut()
            .flatten()
            .find(|c| c.token == id && !c.closing)
            .ok_or_else(denied)
    }
    fn make_room(&mut self, side: usize) -> bool {
        let Some(old) = self.slots[side].as_ref() else {
            return true;
        };
        if !old.closing {
            return false;
        }
        let (live, retired) = self.slots.split_at_mut(2);
        let Some(free) = retired.iter_mut().find(|s| s.is_none()) else {
            return false;
        };
        *free = live[side].take();
        true
    }
    fn begin(&mut self, now: Instant) -> io::Result<(u128, CallId)> {
        if self.slots.iter().flatten().any(|c| !c.closing) || !self.make_room(0) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let wire = self.next[0];
        let mut call = Call::new(wire, Phase::Offering, now)?;
        call.deadline += TRAVEL;
        let token = call.token;
        self.next[0] = wire.checked_add(2).ok_or_else(denied)?;
        self.slots[0] = Some(call);
        Ok((wire, token))
    }
    fn receive(
        &mut self,
        wire: u128,
        packet: Packet,
        now: Instant,
    ) -> io::Result<(CallEvent, Option<Packet>)> {
        use CallEvent::*;
        use Packet as P;
        if matches!(packet, P::Ring) {
            if wire != self.next[1] || !self.make_room(1) {
                return Err(invalid());
            }
            self.next[1] = wire.checked_add(2).ok_or_else(invalid)?;
            let mut call = Call::new(wire, Phase::Ringing, now)?;
            let reply =
                if self.slots[0].as_ref().is_some_and(|c| !c.closing) || !self.rings.admit(now) {
                    call.close();
                    let event = match &self.slots[0] {
                        Some(m) if m.phase == Phase::Offering && !m.closing => Crossed(m.token),
                        _ => Ignored,
                    };
                    (event, Some(P::End))
                } else {
                    (Incoming(call.token), None)
                };
            self.slots[1] = Some(call);
            return Ok(reply);
        }
        let slot = self
            .slots
            .iter_mut()
            .find(|s| s.as_ref().is_some_and(|c| c.wire == wire))
            .ok_or_else(invalid)?;
        let c = slot.as_mut().unwrap();
        // Keep the normal sequence, consent and rate checks even when
        // samples arrived too late for playback.
        let mut answer = false;
        let (packet, late) = match packet {
            P::TimedPulse {
                elapsed_ms,
                heard_ms,
                pause,
                paused,
            } => {
                answer = c
                    .timing
                    .feedback(elapsed_ms, heard_ms, pause, paused, now)?;
                (P::Pulse, false)
            }
            P::Timed {
                elapsed_ms,
                track,
                samples,
            } => {
                let late = c.timing.late(elapsed_ms, now)?;
                let packet = match track {
                    Track::Voice(sequence) => P::Audio { sequence, samples },
                    Track::Screen(view) => {
                        P::Screen(damson_core::voice::screen::Screen::Sound(view, samples))
                    }
                };
                (packet, late)
            }
            packet => (packet, false),
        };
        let event = match packet {
            P::NoAnswer if c.phase != Phase::Offering => return Err(invalid()),
            P::End | P::NoAnswer => {
                let event = if c.closing {
                    Ignored
                } else {
                    let id = c.token;
                    *slot = None;
                    if matches!(packet, P::NoAnswer) {
                        NoAnswer(id)
                    } else {
                        Ended(id)
                    }
                };
                (event, Some(P::Ended))
            }
            P::Ended if c.closing => {
                *slot = None;
                (Ignored, None)
            }
            P::Answer if c.phase == Phase::Offering => {
                if c.closing {
                    (Ignored, None)
                } else if c.deadline <= now {
                    c.close();
                    (NoAnswer(c.token), Some(P::End))
                } else {
                    c.timing = Timing::new(now);
                    c.activate(now);
                    (Connected(c.token), Some(P::Start))
                }
            }
            P::Start if c.phase == Phase::Answering => {
                c.phase = Phase::Active;
                if c.closing {
                    (Ignored, None)
                } else if c.deadline <= now {
                    c.close();
                    (Ended(c.token), Some(P::End))
                } else {
                    c.activate(now);
                    (Connected(c.token), None)
                }
            }
            P::Pulse if c.phase == Phase::Active => {
                if !c.closing && now < c.deadline {
                    c.deadline = now + SILENCE_LIMIT;
                    let reply = answer.then(|| c.timing.pulse(now));
                    (Pulse(c.token, c.deadline), reply)
                } else {
                    (Ignored, None)
                }
            }
            P::Audio { sequence, samples } => (c.audio(sequence, samples, now, late)?, None),
            P::Screen(_) if c.phase == Phase::Active && (c.closing || now >= c.deadline) => {
                (Ignored, None)
            }
            P::Screen(packet) if c.phase == Phase::Active => {
                use damson_core::voice::screen::Screen as S;
                let got = |view| Some(P::Screen(S::Got(view)));
                match c.sharing.receive(packet, now)? {
                    Update::Ignored => (Ignored, None),
                    Update::Control(S::Sound(..))
                        if late || c.settings.deafened() || !c.sharing.admit_playback(now) =>
                    {
                        (Ignored, None)
                    }
                    Update::Control(packet) => (Screen(c.token, packet), None),
                    Update::Piece(view) => (Ignored, got(view)),
                    Update::Picture(view, bytes) => (Picture(c.token, view, bytes), got(view)),
                    Update::Sent(took) => (PictureSent(c.token, took), None),
                }
            }
            _ => return Err(invalid()),
        };
        Ok(event)
    }
}
impl Session {
    /// Swap in the friend's history before reading the first event. Swap it
    /// back out before finishing the session, even if the link has closed.
    pub fn swap_ring_history(&mut self, history: &mut RingHistory) {
        if let Some(calls) = &mut self.calls {
            std::mem::swap(&mut calls.rings, history);
        }
    }

    fn calls(&mut self) -> io::Result<&mut Calls> {
        if self.link.is_none() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        self.calls
            .as_mut()
            .ok_or_else(|| io::ErrorKind::Unsupported.into())
    }
    fn voice_packet(&mut self, id: u128, packet: Packet, until: Instant) -> io::Result<()> {
        self.write(Frame::Call { id, packet }, self.pending.limit(until))
    }
    pub(super) fn timed_audio(&self) -> bool {
        self.link
            .as_ref()
            .is_some_and(|link| link.protocol == crate::tls::Protocol::Timed)
    }
    pub(super) fn receive_voice(
        &mut self,
        id: u128,
        packet: Packet,
        until: Instant,
    ) -> io::Result<CallEvent> {
        match &packet {
            Packet::Timed { .. } | Packet::TimedPulse { .. } if !self.timed_audio() => {
                return Err(invalid());
            }
            Packet::Pulse | Packet::Audio { .. } | Packet::Screen(Screen::Sound(..))
                if self.timed_audio() =>
            {
                return Err(invalid());
            }
            Packet::Screen(_) if !self.supports_screen() => return Err(invalid()),
            _ => {}
        }
        let (event, response) = self.calls()?.receive(id, packet, Instant::now())?;
        if let Some(reply) = response {
            self.voice_packet(id, reply, until)?;
        }
        // Send the calibration pulse before the first audio block.
        if let CallEvent::Connected(token) = event
            && self.timed_audio()
        {
            let pulse = self.calls()?.active(token)?.timing.pulse(Instant::now());
            self.voice_packet(id, pulse, until)?;
        }
        Ok(event)
    }
    pub fn ring(&mut self, until: Instant) -> io::Result<CallId> {
        let (wire, token) = self.calls()?.begin(Instant::now())?;
        self.voice_packet(wire, Packet::Ring, until)?;
        Ok(token)
    }
    pub fn answer(&mut self, id: CallId, until: Instant) -> io::Result<()> {
        let c = self.calls()?.active(id)?;
        let now = Instant::now();
        if c.phase != Phase::Ringing || now >= c.deadline {
            return Err(denied());
        }
        c.answer(now);
        let wire = c.wire;
        self.voice_packet(wire, Packet::Answer, until)
    }
    pub fn hang_up(&mut self, id: CallId, until: Instant) -> io::Result<()> {
        let c = self.calls()?.active(id)?;
        let wire = c.wire;
        c.close();
        self.voice_packet(wire, Packet::End, until)
    }
    pub fn control(&mut self, id: CallId) -> io::Result<&mut Controls> {
        Ok(&mut self.calls()?.active(id)?.settings)
    }
    pub fn voice(&mut self, id: CallId, samples: Samples, until: Instant) -> io::Result<bool> {
        let timed = self.timed_audio();
        let c = self.calls()?.active(id)?;
        if c.phase != Phase::Active {
            return Err(denied());
        }
        if c.settings.muted() {
            return Ok(false);
        }
        let Some(packet) = c.audio_packet(Track::Voice(c.sent), samples, Instant::now(), timed)
        else {
            return Ok(false);
        };
        c.sent = c.sent.checked_add(1).ok_or_else(denied)?;
        let wire = c.wire;
        self.voice_packet(wire, packet, until)?;
        Ok(true)
    }
    pub fn expire_call(&mut self, until: Instant) -> io::Result<Option<CallId>> {
        let now = Instant::now();
        let timed = self.timed_audio();
        let interval = if timed { REFRESH } else { LEGACY_REFRESH };
        if self.calls.is_none() {
            return Ok(None);
        }
        let Some(c) = self
            .calls()?
            .slots
            .iter_mut()
            .flatten()
            .find(|c| !c.closing)
        else {
            return Ok(None);
        };
        let wire = c.wire;
        if now >= c.deadline {
            let id = c.token;
            let response = if c.phase == Phase::Ringing {
                Packet::NoAnswer
            } else {
                Packet::End
            };
            c.close();
            self.voice_packet(wire, response, until)?;
            return Ok(Some(id));
        }
        if c.phase == Phase::Active && now >= c.refresh {
            c.refresh = now + interval;
            let pulse = if timed {
                c.timing.pulse(now)
            } else {
                Packet::Pulse
            };
            self.voice_packet(wire, pulse, until)?;
        }
        Ok(None)
    }
}
