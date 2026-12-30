//! A short per-call buffer. Device callbacks only try the lock. A blocked
//! callback skips capture or plays silence. No I/O while holding this lock.
use super::playback::Playback;
use super::speech::Speech;
use crate::link::{Ask, CallId, ChatId, Management, Speaking, Voice};
use damson_core::voice::{SAMPLES, Samples};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, mpsc::SyncSender},
    time::{Duration, Instant, SystemTime},
};
// The window refreshes a physically held shortcut every 50 ms. Missing
// releases and stalled event handling must not leave the microphone live.
const KEY_TIMEOUT: Duration = Duration::from_millis(200);
const BUFFER: usize = 3;
const MAX_WAIT: Duration = Duration::from_millis(60);
type Queue = VecDeque<(Instant, Samples)>;
fn append(q: &mut Queue, at: Instant, data: Samples) {
    if q.len() == BUFFER {
        q.pop_front();
    }
    q.push_back((at, data));
}
fn take(q: &mut Queue) -> Option<Samples> {
    while let Some((at, data)) = q.pop_front() {
        if at.elapsed() <= MAX_WAIT {
            return Some(data);
        }
    }
    None
}
struct Line {
    call: CallId,
    chat: ChatId,
    ready: bool,
    until: Instant,
    last_pulse: SystemTime,
    expired: std::cell::Cell<bool>,
    ended: bool,
    voice: Voice,
    // The window can have a newer request than the worker. This extra
    // gate only takes permission away while an earlier reply is pending.
    hold: Voice,
    target: Voice,
    pending: usize,
    blocked: bool,
    capture_id: u64,
    press: Option<(Instant, SystemTime)>,
    speech_id: u64,
    render_id: u64,
    sent: Queue,
    received: Playback,
    screen: Playback,
    sharing: bool,
    // Blocks that were sent, and blocks of the friend without screen sound.
    mine: Speech,
    friend: Speech,
}
impl Line {
    fn new(call: CallId, chat: ChatId) -> Self {
        Self {
            call,
            chat,
            ready: false,
            until: Instant::now(),
            last_pulse: SystemTime::now(),
            expired: std::cell::Cell::new(false),
            ended: false,
            voice: Voice::default(),
            hold: Voice::default(),
            target: Voice::default(),
            pending: 0,
            blocked: false,
            capture_id: 0,
            press: None,
            speech_id: 0,
            render_id: 0,
            sent: Queue::with_capacity(BUFFER),
            received: Playback::new(Instant::now()),
            screen: Playback::new(Instant::now()),
            sharing: false,
            mine: Speech::default(),
            friend: Speech::default(),
        }
    }
    fn stop_if_needed(&mut self, ask: &Ask) {
        match ask {
            Ask::EndCall(id) if *id == self.call => self.ended = true,
            Ask::StopSharing(id) if *id == self.call => self.sharing = false,
            Ask::GoOffline | Ask::Shutdown => self.ended = true,
            Ask::Manage {
                chat,
                change: Management::Block | Management::Remove,
                ..
            } if *chat == self.chat => self.ended = true,
            _ => return,
        }
        self.silence();
    }
    fn pressed(&self) -> bool {
        self.press.is_some_and(|(tick, wall)| {
            tick.elapsed() < KEY_TIMEOUT && wall.elapsed().is_ok_and(|age| age < KEY_TIMEOUT)
        })
    }

    // Discard both queued samples and any partial block held by the device.
    // Key changes leave the device running, unlike mute and deafen.
    fn release(&mut self) {
        self.press = None;
        self.sent.clear();
        self.mine.stop();
        if let Some(next) = self.speech_id.checked_add(1) {
            self.speech_id = next;
        } else {
            self.ended = true;
        }
    }

    fn silence(&mut self) {
        if self.voice.muted || self.hold.muted || self.voice.deaf || self.hold.deaf || self.ended {
            self.press = None;
            if let Some(next) = self.capture_id.checked_add(1) {
                self.capture_id = next;
            } else {
                self.ended = true;
            }
            self.sent.clear();
            self.mine.stop();
        }
        if self.voice.deaf || self.hold.deaf || self.ended {
            if let Some(next) = self.render_id.checked_add(1) {
                self.render_id = next;
            } else {
                self.ended = true;
            }
            self.received.clear();
            self.screen.clear();
            self.friend.stop();
        }
    }
    fn current(&self) -> bool {
        if !self.ready || self.ended || self.expired.get() {
            return false;
        }
        // Monotonic time can stop during sleep. Tolerate small wall-clock
        // corrections, but never revive a grant once either limit elapsed.
        let elapsed = self.last_pulse.elapsed().unwrap_or_else(|e| e.duration());
        let expired =
            Instant::now() >= self.until || elapsed >= damson_transport::voice::SILENCE_LIMIT;
        self.expired.set(expired);
        !expired
    }
    fn enabled(&self) -> bool {
        self.current() && !self.voice.deaf && !self.hold.deaf
    }
}
#[derive(Default)]
struct Slot {
    line: Option<Line>,
    push_to_talk: bool,
}

#[derive(Clone, Default)]
pub(crate) struct Port(Arc<Mutex<Slot>>);
impl Port {
    /// Apply the profile preference even when shortcut registration fails.
    pub(crate) fn set_push_to_talk(&self, enabled: bool) {
        let Ok(mut slot) = self.0.lock() else { return };
        slot.push_to_talk = enabled;
        if let Some(line) = &mut slot.line {
            line.release();
        }
    }

    /// Only a live call can receive a grant. Bypass the worker queue so
    /// congestion cannot postpone a key release.
    pub(crate) fn push_to_talk(&self, call: CallId, held: bool) {
        let Ok(mut slot) = self.0.lock() else { return };
        if !slot.push_to_talk {
            return;
        }
        let Some(line) = slot.line.as_mut().filter(|line| line.call == call) else {
            return;
        };
        if held && line.enabled() && !line.voice.muted && !line.hold.muted {
            if !line.pressed() {
                line.release();
            }
            line.press = Some((Instant::now(), SystemTime::now()));
        } else if line.press.is_some() {
            line.release();
        }
    }

    pub(super) fn open(&self, call: CallId, chat: ChatId) {
        let mut slot = self.0.lock().unwrap();
        if !slot
            .line
            .as_ref()
            .is_some_and(|m| m.call == call && m.chat == chat)
        {
            slot.line = Some(Line::new(call, chat));
        }
    }
    pub(super) fn discard(&self, id: CallId) {
        self.0.lock().unwrap().line.take_if(|m| m.call == id);
    }
    // Reserve the identity before either queue can delay the request.
    // Retry of an existing request must preserve its cancellation.
    fn reserve(slot: &mut Slot, ask: &Ask) {
        if slot.line.is_none()
            && let Ask::Call { chat, ticket } = ask
        {
            slot.line = Some(Line::new(CallId::Mine(*ticket), *chat));
        }
    }
    pub(super) fn permitted(&self, id: CallId, chat: ChatId) -> bool {
        self.0
            .lock()
            .unwrap()
            .line
            .as_ref()
            .is_some_and(|m| m.call == id && m.chat == chat && !m.ended && !m.ready)
    }
    pub(crate) fn hold(&self, id: CallId, target: Voice) {
        let Ok(mut slot) = self.0.lock() else { return };
        if let Some(m) = slot.line.as_mut().filter(|m| m.call == id && !m.ended) {
            m.target = target;
            m.hold.muted |= target.muted;
            m.hold.deaf |= target.deaf;
            m.silence();
        }
    }
    pub(crate) fn stop_if_needed(&self, ask: &Ask) {
        let Ok(mut slot) = self.0.lock() else { return };
        Self::reserve(&mut slot, ask);
        if let Some(m) = slot.line.as_mut() {
            m.stop_if_needed(ask);
        }
    }
    pub(super) fn ready(&self, id: CallId) -> bool {
        let mut line = self.0.lock().unwrap();
        let Some(m) = line.line.as_mut().filter(|x| x.call == id && !x.ended) else {
            return false;
        };
        m.ready = true;
        m.last_pulse = SystemTime::now();
        m.until = Instant::now() + damson_transport::voice::SILENCE_LIMIT;
        true
    }
    pub(super) fn refresh(&self, id: CallId, until: Instant) {
        let mut slot = self.0.lock().unwrap();
        if let Some(m) = slot.line.as_mut().filter(|m| m.call == id && m.current()) {
            m.until = until;
            m.last_pulse = SystemTime::now();
        }
    }
    /// None ends the device owner. Some(None) closes just this direction
    /// until the user unmutes or undeafens.
    pub(super) fn permission(&self, call: CallId, capture: bool) -> Option<Option<u64>> {
        let line = self.0.lock().ok()?;
        let m = line
            .line
            .as_ref()
            .filter(|m| m.call == call && m.current())?;
        let open = m.enabled() && !(capture && (m.voice.muted || m.hold.muted));
        Some(open.then_some(if capture { m.capture_id } else { m.render_id }))
    }
    pub(super) fn ending(&self, id: CallId) -> bool {
        self.0
            .lock()
            .unwrap()
            .line
            .as_ref()
            .is_some_and(|m| m.call == id && m.ended)
    }
    pub(super) fn close(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).line.take();
    }
    // Suppress immediately even if the worker has stalled. A queued
    // unmute cannot undo a later mute or a pending local hangup.
    pub(super) fn submit(&self, tx: &SyncSender<Ask>, ask: Ask) -> Result<(), ()> {
        let mut slot = self.0.lock().map_err(|_| ())?;
        Self::reserve(&mut slot, &ask);
        let Some(m) = slot.line.as_mut() else {
            return tx.try_send(ask).map_err(|_| ());
        };
        if let Ask::SetVoice { call, voice } = &ask
            && *call == m.call
        {
            m.voice.muted |= voice.muted;
            m.voice.deaf |= voice.deaf;
            m.silence();
            let sent = tx.try_send(ask).is_ok();
            if sent {
                m.pending += 1;
                m.blocked = false;
                return Ok(());
            }
            m.blocked = true;
            return Err(());
        }
        m.stop_if_needed(&ask);
        if matches!(ask, Ask::StartSharing{call, ..} if call == m.call && m.current()) {
            tx.try_send(ask).map_err(|_| ())?;
            m.sharing = true;
            return Ok(());
        }
        tx.try_send(ask).map_err(|_| ())
    }
    pub(super) fn apply(&self, id: CallId, voice: Voice) -> Option<Voice> {
        let mut line = self.0.lock().ok()?;
        let m = line.line.as_mut().filter(|m| m.call == id && !m.ended)?;
        m.pending = m.pending.saturating_sub(1);
        if m.pending == 0 && !m.blocked {
            m.voice = voice;
            if voice == m.target {
                m.hold = Voice::default();
            }
        }
        m.silence();
        Some(m.voice)
    }
    // Never block a callback on a descheduled worker. A bounded retry
    // covers short overlaps between capture and playback on different cores.
    fn try_line(&self) -> Option<MutexGuard<'_, Slot>> {
        for _ in 0..500 {
            if let Ok(line) = self.0.try_lock() {
                return Some(line);
            }
            std::hint::spin_loop();
        }
        None
    }
    pub(super) fn outgoing(&self, id: CallId) -> Option<Samples> {
        let mut slot = self.0.lock().ok()?;
        let required = slot.push_to_talk;
        let m = slot
            .line
            .as_mut()
            .filter(|m| m.call == id && m.enabled() && !m.voice.muted && !m.hold.muted)?;
        if required && !m.pressed() {
            if m.press.is_some() {
                m.release();
            }
            return None;
        }
        let data = take(&mut m.sent)?;
        m.mine.hear(Instant::now(), data.as_slice());
        Some(data)
    }
    /// Nobody speaks in a call that has ended or lost its connection.
    pub(super) fn speaking(&self, id: CallId) -> Speaking {
        let Ok(slot) = self.0.lock() else {
            return Speaking::default();
        };
        let line = slot.line.as_ref().filter(|m| m.call == id && m.enabled());
        let now = Instant::now();
        line.map_or(Speaking::default(), |m| Speaking {
            mine: m.mine.active(now),
            friend: m.friend.active(now),
        })
    }
    pub(super) fn sharing(&self, id: CallId) -> bool {
        self.0.lock().is_ok_and(|slot| {
            slot.line
                .as_ref()
                .is_some_and(|m| m.call == id && m.current() && m.sharing)
        })
    }
    pub(super) fn screen_sound(&self, id: CallId, data: Option<Samples>) {
        let mut slot = self.0.lock().unwrap();
        if let Some(m) = slot.line.as_mut().filter(|m| m.call == id) {
            match data {
                Some(samples) if m.enabled() => m.screen.push(Instant::now(), samples),
                Some(_) => {}
                None => m.screen.clear(),
            }
        }
    }
    pub(super) fn incoming(&self, id: CallId, data: Samples) {
        let mut slot = self.0.lock().unwrap();
        if let Some(m) = slot.line.as_mut().filter(|m| m.call == id && m.enabled()) {
            let now = Instant::now();
            m.friend.hear(now, data.as_slice());
            m.received.push(now, data);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Callback {
    Complete,
    Busy,
    Empty,
    Retired,
}
pub(crate) struct Microphone {
    speech_id: u64,
    port: Port,
    call: CallId,
    turn: u64,
    block: Samples,
    used: usize,
    since: Instant,
}
pub(crate) struct Speaker {
    port: Port,
    call: CallId,
    turn: u64,
    block: Samples,
    used: usize,
    since: Instant,
}
impl Microphone {
    pub(crate) fn new(port: Port, call: CallId) -> Option<Self> {
        let (turn, speech_id) = port
            .0
            .lock()
            .ok()?
            .line
            .as_ref()
            .filter(|m| m.call == call && m.enabled() && !m.voice.muted && !m.hold.muted)
            .map(|m| (m.capture_id, m.speech_id))?;
        Some(Self {
            speech_id,
            port,
            call,
            turn,
            block: Box::new([0; SAMPLES]),
            used: 0,
            since: Instant::now(),
        })
    }
    pub(crate) fn heard(&mut self, mut data: &[i16]) -> Callback {
        while !data.is_empty() {
            let now = Instant::now();
            if self.used > 0 && now.saturating_duration_since(self.since) >= MAX_WAIT {
                self.block.fill(0);
                self.used = 0;
            }
            if self.used == 0 {
                self.since = now;
            }
            let n = data.len().min(SAMPLES - self.used);
            let fresh = (n + self.used == SAMPLES).then(|| Box::new([0; SAMPLES]));
            let Some(mut slot) = self.port.try_line() else {
                self.used = 0;
                self.block.fill(0);
                return Callback::Busy;
            };
            let required = slot.push_to_talk;
            let Some(m) = slot.line.as_mut().filter(|m| {
                m.call == self.call
                    && m.enabled()
                    && !m.voice.muted
                    && !m.hold.muted
                    && self.turn == m.capture_id
            }) else {
                self.used = 0;
                self.block.fill(0);
                return Callback::Retired;
            };
            if self.speech_id != m.speech_id || (required && !m.pressed()) {
                // A callback straddling a press can contain pre-press audio.
                self.speech_id = m.speech_id;
                self.used = 0;
                self.block.fill(0);
                return Callback::Empty;
            }
            self.block[self.used..][..n].copy_from_slice(&data[..n]);
            self.used += n;
            data = &data[n..];
            if let Some(empty) = fresh {
                append(
                    &mut m.sent,
                    self.since,
                    std::mem::replace(&mut self.block, empty),
                );
                self.used = 0;
            }
        }
        Callback::Complete
    }
}
impl Speaker {
    pub(crate) fn new(port: Port, call: CallId) -> Option<Self> {
        let turn = port
            .0
            .lock()
            .ok()?
            .line
            .as_ref()
            .filter(|m| m.call == call && m.enabled())?
            .render_id;
        Some(Self {
            port,
            call,
            turn,
            block: Box::new([0; SAMPLES]),
            used: 0,
            since: Instant::now(),
        })
    }
    pub(crate) fn play(&mut self, mut out: &mut [i16]) -> Callback {
        while !out.is_empty() {
            let Some(mut slot) = self.port.try_line() else {
                out.fill(0);
                return Callback::Busy;
            };
            let Some(m) = slot
                .line
                .as_mut()
                .filter(|m| m.call == self.call && m.enabled() && self.turn == m.render_id)
            else {
                self.used = 0;
                self.block.fill(0);
                out.fill(0);
                return Callback::Retired;
            };
            let now = Instant::now();
            if self.used > 0
                && now.saturating_duration_since(self.since) >= super::playback::MAX_AGE
            {
                self.used = 0;
                self.block.fill(0);
            }
            if self.used == 0 {
                (self.since, self.block) =
                    match (m.received.pull_timed(now), m.screen.pull_timed(now)) {
                        (Some((t, mut voice)), Some((at, audio))) => {
                            for (v, s) in voice.iter_mut().zip(audio.iter()) {
                                *v = v.saturating_add(*s / 2);
                            }
                            (t.min(at), voice)
                        }
                        (Some(one), None) | (None, Some(one)) => one,
                        _ => {
                            out.fill(0);
                            return Callback::Empty;
                        }
                    };
            }
            let n = out.len().min(SAMPLES - self.used);
            let (now, later) = out.split_at_mut(n);
            now.copy_from_slice(&self.block[self.used..][..n]);
            self.used = (self.used + n) % SAMPLES;
            out = later;
        }
        Callback::Complete
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;
    impl Port {
        fn capture(&self, id: CallId, data: Samples) -> bool {
            let Some(mut line) = self.try_line() else {
                return false;
            };
            let Some(m) = line
                .line
                .as_mut()
                .filter(|m| m.call == id && m.enabled() && !m.voice.muted && !m.hold.muted)
            else {
                return false;
            };
            append(&mut m.sent, Instant::now(), data);
            true
        }
        fn playback(&self, id: CallId) -> Option<Samples> {
            let mut slot = self.try_line()?;
            let m = slot.line.as_mut().filter(|m| m.call == id && m.enabled())?;
            m.received.pull(Instant::now())
        }
    }
    #[test]
    fn only_audible_voices_count_as_speaking() {
        let loud = || -> Samples { Box::new([3000; SAMPLES]) };
        let (p, _, _) = pair();
        let talk = |p: &Port| {
            for _ in 0..3 {
                assert!(p.capture(ID, loud()));
                assert!(p.outgoing(ID).is_some());
                p.incoming(ID, loud());
            }
        };
        let is = |mine, friend| Speaking { mine, friend };
        assert_eq!(p.speaking(ID), is(false, false));
        for _ in 0..3 {
            p.screen_sound(ID, Some(loud()));
        }
        assert_eq!(p.speaking(ID), is(false, false), "a shared screen");
        talk(&p);
        assert_eq!(p.speaking(ID), is(true, true));
        assert_eq!(p.speaking(CallId::Theirs(9)), is(false, false));
        p.hold(ID, MUTE);
        assert_eq!(p.speaking(ID), is(false, true));
        set(&p, Voice::default());
        talk(&p);
        assert_eq!(p.speaking(ID), is(true, true));
        p.hold(ID, DEAF);
        assert_eq!(p.speaking(ID), is(false, false));
        // Nothing from before comes back.
        set(&p, Voice::default());
        assert_eq!(p.speaking(ID), is(false, false));
        talk(&p);
        p.set_push_to_talk(true);
        assert_eq!(p.speaking(ID), is(false, true), "the key isn't held");
        p.stop_if_needed(&Ask::EndCall(ID));
        assert_eq!(p.speaking(ID), is(false, false));
    }
    #[test]
    fn muted_calls_open_only_a_speaker() {
        let (p, _, _) = pair();
        set(&p, MUTE);
        assert!(Microphone::new(p.clone(), ID).is_none());
        assert!(Speaker::new(p.clone(), ID).is_some());
        set(&p, DEAF);
        assert!(Speaker::new(p.clone(), ID).is_none());
        assert!(Microphone::new(p, ID).is_none());
    }
    #[test]
    fn saved_remainder_uses_receive_time_including_initial_wait() {
        let (p, _, mut speaker) = pair();
        let now = Instant::now();
        let start = now - super::super::playback::MAX_AGE + Duration::from_millis(40);
        let mut slot = p.0.lock().unwrap();
        let m = slot.line.as_mut().unwrap();
        m.received.push(start, data());
        drop(slot);
        assert_eq!(speaker.play(&mut [0; 17]), Callback::Complete);
        assert_eq!(speaker.since, start);
        speaker.since = now - super::super::playback::MAX_AGE;
        let mut out = [-1; 55];
        assert_eq!(speaker.play(&mut out), Callback::Empty);
        assert_eq!(out, [0; 55]);
    }
    #[test]
    fn a_scheduled_new_call_never_reuses_old_devices() {
        let (p, mut mic, mut speaker) = pair();
        p.incoming(ID, data());
        p.incoming(ID, data());
        assert_eq!(mic.heard(&[4; 13]), Callback::Complete);
        assert_eq!(speaker.play(&mut [0; 15]), Callback::Complete);
        let other = CallId::Theirs(18);
        p.open(other, CHAT);
        assert!(p.ready(other));
        p.incoming(other, data());
        p.incoming(other, data());
        let mut out = [-1; SAMPLES * 2 + 9];
        assert_eq!(speaker.play(&mut out), Callback::Retired);
        assert_eq!(out, [0; SAMPLES * 2 + 9]);
        assert_eq!(mic.heard(&[6; SAMPLES * 2 + 9]), Callback::Retired);
        assert!(p.outgoing(other).is_none());
        let mut next = Speaker::new(p, other).unwrap();
        assert_eq!(next.play(&mut out), Callback::Empty);
        assert_eq!(out[..SAMPLES * 2], [2; SAMPLES * 2]);
        assert_eq!(out[SAMPLES * 2..], [0; 9]);
    }
    fn set(p: &Port, voice: Voice) {
        let (tx, rx) = sync_channel(1);
        p.hold(ID, voice);
        p.submit(&tx, request(voice)).unwrap();
        assert!(rx.try_recv().is_ok());
        assert_eq!(p.apply(ID, voice), Some(voice));
    }
    fn pair() -> (Port, Microphone, Speaker) {
        let p = Port::default();
        p.open(ID, CHAT);
        assert!(p.ready(ID));
        let mic = Microphone::new(p.clone(), ID).unwrap();
        let speaker = Speaker::new(p.clone(), ID).unwrap();
        (p, mic, speaker)
    }
    #[test]
    fn push_to_talk_drops_partial_and_queued_samples_without_restarting_input() {
        let (p, mut mic, _) = pair();
        let device = p.permission(ID, true);
        p.set_push_to_talk(true);
        assert_eq!(mic.heard(&[1; SAMPLES]), Callback::Empty);
        assert!(p.outgoing(ID).is_none());
        p.push_to_talk(ID, true);
        assert_eq!(mic.heard(&[2; SAMPLES]), Callback::Empty);
        mic.heard(&[3; SAMPLES]);
        mic.heard(&[4; 11]);
        p.push_to_talk(ID, false);
        assert!(p.outgoing(ID).is_none());
        p.push_to_talk(ID, true);
        assert_eq!(mic.heard(&[5; SAMPLES - 11]), Callback::Empty);
        assert!(p.outgoing(ID).is_none());
        mic.heard(&[6; SAMPLES]);
        p.push_to_talk(ID, true);
        assert!(p.outgoing(ID).is_some_and(|s| s.iter().all(|v| *v == 6)));
        assert_eq!(p.permission(ID, true), device);
        p.set_push_to_talk(false);
        mic.heard(&[7; SAMPLES]);
        mic.heard(&[8; SAMPLES]);
        assert!(p.outgoing(ID).is_some_and(|s| s.iter().all(|v| *v == 8)));
    }

    #[test]
    fn a_stalled_shortcut_cannot_leave_capture_enabled() {
        for sleep in [false, true] {
            let (p, mut mic, _) = pair();
            p.set_push_to_talk(true);
            p.push_to_talk(ID, true);
            mic.heard(&[1; SAMPLES]);
            mic.heard(&[2; SAMPLES]);
            {
                let mut slot = p.0.lock().unwrap();
                let line = slot.line.as_mut().unwrap();
                assert!(!line.sent.is_empty());
                let (tick, wall) = line.press.as_mut().unwrap();
                if sleep {
                    *wall -= KEY_TIMEOUT;
                } else {
                    *tick -= KEY_TIMEOUT;
                }
            }
            assert!(p.outgoing(ID).is_none());
            assert_eq!(mic.heard(&[3; SAMPLES]), Callback::Empty);
            assert!(p.outgoing(ID).is_none());
            p.push_to_talk(ID, true);
            mic.heard(&[4; SAMPLES]);
            assert!(p.outgoing(ID).is_none());
            mic.heard(&[5; SAMPLES]);
            assert!(p.outgoing(ID).is_some_and(|s| s.iter().all(|v| *v == 5)));
        }
    }

    #[test]
    fn a_hold_cannot_override_mute_deafen_or_another_call() {
        for state in [MUTE, DEAF] {
            let (p, mut mic, _) = pair();
            p.set_push_to_talk(true);
            p.push_to_talk(ID, true);
            mic.heard(&[1; SAMPLES]);
            mic.heard(&[2; SAMPLES]);
            set(&p, state);
            p.push_to_talk(ID, true);
            assert_eq!(p.permission(ID, true), Some(None));
            set(&p, Voice::default());
            let mut fresh = Microphone::new(p.clone(), ID).unwrap();
            assert_eq!(fresh.heard(&[3; SAMPLES]), Callback::Empty);
            assert!(p.outgoing(ID).is_none());
            let other = CallId::Theirs(19);
            p.open(other, CHAT);
            assert!(p.ready(other));
            p.push_to_talk(ID, true);
            let mut new_mic = Microphone::new(p.clone(), other).unwrap();
            assert_eq!(new_mic.heard(&[4; SAMPLES]), Callback::Empty);
            assert!(p.outgoing(other).is_none());
        }
    }

    #[test]
    fn microphone_cannot_complete_a_block_across_a_rapid_mute() {
        for n in 1..SAMPLES {
            let (p, mut mic, _) = pair();
            mic.heard(&vec![1; n]);
            set(&p, MUTE);
            mic.heard(&[11; SAMPLES]);
            assert!(p.outgoing(ID).is_none());
            set(&p, Voice::default());
            mic.heard(&vec![3; SAMPLES - n]);
            assert!(p.outgoing(ID).is_none(), "old capture after mute");
            mic.heard(&[5; SAMPLES]);
            assert!(p.outgoing(ID).is_none());
            let mut fresh = Microphone::new(p.clone(), ID).unwrap();
            fresh.heard(&[7; SAMPLES]);
            assert!(p.outgoing(ID).is_some_and(|s| s.iter().all(|v| *v == 7)));
        }
    }
    #[test]
    fn a_partial_speaker_callback_cannot_continue_after_deafen_or_hangup() {
        for event in 0..3 {
            for n in 1..SAMPLES {
                let (p, _, mut speaker) = pair();
                p.incoming(ID, data());
                p.incoming(ID, data());
                let mut out = [-1i16; SAMPLES];
                speaker.play(&mut out[..n]);
                assert!(out[..n].iter().all(|v| *v == 2));
                match event {
                    0 => set(&p, DEAF),
                    1 => p.stop_if_needed(&Ask::EndCall(ID)),
                    _ => {
                        set(&p, DEAF);
                        set(&p, Voice::default());
                    }
                }
                speaker.play(&mut out);
                assert!(out.iter().all(|v| *v == 0), "old playback after stop");
            }
        }
    }
    #[test]
    fn speaker_can_continue_while_microphone_is_muted() {
        let (p, _, mut speaker) = pair();
        p.incoming(ID, data());
        p.incoming(ID, data());
        let mut out = [-1i16; SAMPLES];
        speaker.play(&mut out[..17]);
        set(&p, MUTE);
        speaker.play(&mut out[17..]);
        assert!(out.iter().all(|v| *v == 2));
    }
    #[test]
    fn old_devices_cannot_consume_the_first_block_after_permission_returns() {
        for event in 0..5 {
            let (p, mut mic, mut speaker) = pair();
            p.incoming(ID, data());
            p.incoming(ID, data());
            assert_eq!(mic.heard(&[4; 13]), Callback::Complete);
            assert_eq!(speaker.play(&mut [0; 15]), Callback::Complete);
            match event {
                0 => {
                    set(&p, DEAF);
                    set(&p, Voice::default());
                }
                1 => {
                    p.hold(ID, DEAF);
                }
                2 => {
                    p.0.lock().unwrap().line.as_mut().unwrap().until = Instant::now();
                }
                3 => {
                    p.close();
                }
                _ => p.stop_if_needed(&Ask::Shutdown),
            }
            p.incoming(ID, data());
            p.incoming(ID, data());
            let mut out = [-1; SAMPLES];
            assert_eq!(speaker.play(&mut out), Callback::Retired);
            assert_eq!(out, [0; SAMPLES]);
            assert_eq!(mic.heard(&[5; SAMPLES]), Callback::Retired);
            assert!(p.outgoing(ID).is_none());
            assert_eq!(speaker.block[..], [0; SAMPLES]);
            assert_eq!(mic.block[..], [0; SAMPLES]);
            if event == 0 {
                let mut new = Speaker::new(p, ID).unwrap();
                assert_eq!(new.play(&mut out), Callback::Complete);
                assert_eq!(out, [2; SAMPLES]);
            } else {
                assert!(Speaker::new(p, ID).is_none());
            }
        }
    }
    #[test]
    fn an_exhausted_permission_closes_the_line() {
        for mic in [true, false] {
            let (p, _, _) = pair();
            let mut slot = p.0.lock().unwrap();
            let m = slot.line.as_mut().unwrap();
            if mic {
                m.capture_id = u64::MAX;
            } else {
                m.render_id = u64::MAX;
            }
            drop(slot);
            p.hold(ID, DEAF);
            assert!(p.ending(ID));
            assert!(!p.ready(ID));
        }
    }
    #[test]
    fn old_fragments_expire_at_the_original_sample_time() {
        let (p, mut mic, mut speaker) = pair();
        mic.heard(&[7; 14]);
        p.incoming(ID, data());
        p.incoming(ID, data());
        speaker.play(&mut [0; 15]);
        std::thread::sleep(Duration::from_millis(225));
        let mut out = [-1; SAMPLES];
        speaker.play(&mut out);
        assert_eq!(out, [0; SAMPLES], "old speaker fragment");
        mic.heard(&[8; SAMPLES - 14]);
        assert!(p.outgoing(ID).is_none(), "old capture fragment");
    }
    #[test]
    fn a_stalled_mic_drops_the_old_piece() {
        let (p, mut mic, _) = pair();
        mic.heard(&[7; 14]);
        std::thread::sleep(Duration::from_millis(75));
        mic.heard(&[8; SAMPLES - 14]);
        assert!(p.outgoing(ID).is_none(), "old capture fragment");
        mic.heard(&[9; 14]);
        let out = p.outgoing(ID).unwrap();
        assert_eq!(out[..SAMPLES - 14], [8; SAMPLES - 14]);
        assert_eq!(out[SAMPLES - 14..], [9; 14]);
    }
    #[test]
    fn a_busy_port_gives_silence_without_skipping_the_saved_fragment() {
        let (p, _, mut speaker) = pair();
        let data = Box::new(std::array::from_fn(|i| (i + 1) as i16));
        p.incoming(ID, data.clone());
        p.incoming(ID, data.clone());
        let mut out = [-1; SAMPLES];
        speaker.play(&mut out[..101]);
        let busy = p.0.lock().unwrap();
        let mut miss = [-1; 40];
        assert_eq!(speaker.play(&mut miss), Callback::Busy);
        assert_eq!(miss, [0; 40]);
        drop(busy);
        speaker.play(&mut out[101..]);
        assert!(out == *data, "fragment skipped");
    }
    fn data() -> Samples {
        Box::new([2; SAMPLES])
    }
    const ID: CallId = CallId::Theirs(4);
    const CHAT: ChatId = ChatId(0);
    const MUTE: Voice = Voice {
        muted: true,
        deaf: false,
    };
    const DEAF: Voice = Voice {
        muted: false,
        deaf: true,
    };
    fn request(voice: Voice) -> Ask {
        Ask::SetVoice { call: ID, voice }
    }
    #[test]
    fn an_unprocessed_call_can_be_canceled() {
        let id = CallId::Mine(crate::link::Ticket(6));
        let request = Ask::Call {
            chat: CHAT,
            ticket: crate::link::Ticket(6),
        };
        let p = Port::default();
        p.stop_if_needed(&request);
        assert!(p.permitted(id, CHAT));
        p.stop_if_needed(&Ask::EndCall(id));
        let (tx, _rx) = sync_channel(1);
        p.submit(&tx, request).unwrap();
        assert!(!p.permitted(id, CHAT));
        p.open(id, CHAT);
        assert!(!p.ready(id));
        p.discard(id);
        p.open(ID, CHAT);
        p.discard(id);
        assert!(p.ready(ID));
    }
    #[test]
    fn immediate_suppression_with_a_full_mailbox() {
        let p = Port::default();
        p.open(ID, CHAT);
        assert!(!p.capture(ID, data()));
        assert!(p.ready(ID));
        let (tx, rx) = sync_channel(1);
        assert!(p.capture(ID, data()));
        p.submit(&tx, request(Voice::default())).unwrap();
        assert!(p.submit(&tx, request(MUTE)).is_err());
        assert!(!p.capture(ID, data()));
        assert!(p.outgoing(ID).is_none());
        assert!(rx.try_recv().is_ok());
        assert!(p.apply(ID, Voice::default()) == Some(MUTE));
        assert!(!p.capture(ID, data()));
        p.submit(&tx, request(MUTE)).unwrap();
        assert!(p.apply(ID, MUTE) == Some(MUTE));
        p.incoming(ID, data());
        assert!(p.playback(ID).is_none());
        p.incoming(ID, data());
        assert!(p.playback(ID).is_some());
        p.incoming(ID, data());
        assert!(p.submit(&tx, request(DEAF)).is_err());
        assert!(p.playback(ID).is_none());
        assert!(!p.capture(ID, data()));
    }
    #[test]
    fn stale_unmute_and_hangup_are_never_applied_to_another_call() {
        let p = Port::default();
        p.open(ID, CHAT);
        p.ready(ID);
        let (tx, _rx) = sync_channel(6);
        p.submit(&tx, request(Voice::default())).unwrap();
        p.submit(&tx, request(DEAF)).unwrap();
        assert!(p.apply(ID, Voice::default()) == Some(DEAF));
        assert!(!p.capture(ID, data()));
        p.submit(&tx, Ask::EndCall(ID)).unwrap();
        assert!(p.apply(ID, DEAF).is_none());
        let next = CallId::Theirs(5);
        p.open(next, CHAT);
        p.ready(next);
        assert!(p.apply(ID, Voice::default()).is_none());
        p.submit(&tx, Ask::EndCall(ID)).unwrap();
        assert!(p.capture(next, data()));
        p.submit(&tx, Ask::GoOffline).unwrap();
        assert!(p.outgoing(next).is_none());
        assert!(!p.capture(next, data()));
    }
    #[test]
    fn ending_does_not_wait_for_the_window_queue() {
        for ask in [
            Ask::Shutdown,
            Ask::GoOffline,
            Ask::EndCall(ID),
            Ask::Manage {
                chat: CHAT,
                ticket: crate::link::Ticket(0),
                change: Management::Block,
            },
            Ask::Manage {
                chat: CHAT,
                ticket: crate::link::Ticket(0),
                change: Management::Remove,
            },
        ] {
            let p = Port::default();
            p.open(ID, CHAT);
            p.ready(ID);
            assert!(p.capture(ID, data()));
            p.incoming(ID, data());
            p.stop_if_needed(&ask);
            assert!(p.ending(ID));
            assert!(p.outgoing(ID).is_none());
            assert!(p.playback(ID).is_none());
            assert!(!p.capture(ID, data()));
        }
    }
    #[test]
    fn mute_while_the_window_waits_for_an_unmute() {
        let p = Port::default();
        p.open(ID, CHAT);
        p.ready(ID);
        let (tx, rx) = sync_channel(1);
        let apply = || {
            let Ask::SetVoice { call, voice } = rx.try_recv().unwrap() else {
                panic!()
            };
            p.apply(call, voice)
        };
        p.submit(&tx, request(MUTE)).unwrap();
        assert_eq!(apply(), Some(MUTE));
        p.submit(&tx, request(Voice::default())).unwrap();
        // Another click while the UI waits on confirmation, before its
        // next command is submitted to the messaging worker.
        p.hold(ID, MUTE);
        assert_eq!(apply(), Some(Voice::default()));
        assert!(!p.capture(ID, data()));
        p.submit(&tx, request(MUTE)).unwrap();
        assert_eq!(apply(), Some(MUTE));
        assert!(!p.capture(ID, data()));
        p.hold(ID, Voice::default());
        assert!(!p.capture(ID, data()));
        p.submit(&tx, request(Voice::default())).unwrap();
        assert_eq!(apply(), Some(Voice::default()));
        assert!(p.capture(ID, data()));
        p.incoming(ID, data());
        p.hold(ID, DEAF);
        assert!(p.playback(ID).is_none());
        assert!(p.outgoing(ID).is_none());
        p.submit(&tx, request(DEAF)).unwrap();
        assert_eq!(apply(), Some(DEAF));
        p.hold(ID, Voice::default());
        p.submit(&tx, request(Voice::default())).unwrap();
        assert_eq!(apply(), Some(Voice::default()));
        assert!(p.playback(ID).is_none());
        assert!(p.outgoing(ID).is_none());
        assert!(p.capture(ID, data()));
    }
    #[test]
    fn small_clock_corrections_are_tolerated_but_expiration_is_final() {
        let (p, mic, _) = pair();
        p.0.lock().unwrap().line.as_mut().unwrap().last_pulse =
            SystemTime::now() + Duration::from_secs(1);
        assert!(p.permission(mic.call, true).flatten().is_some());
        p.0.lock().unwrap().line.as_mut().unwrap().last_pulse =
            SystemTime::now() - Duration::from_secs(18);
        assert_eq!(p.permission(mic.call, true), None);
        p.0.lock().unwrap().line.as_mut().unwrap().last_pulse = SystemTime::now();
        assert_eq!(p.permission(mic.call, true), None);
    }
    #[test]
    fn waking_after_sleep_needs_another_call() {
        let (p, mut mic, mut speaker) = pair();
        let id = mic.call;
        assert!(p.permission(id, true).flatten().is_some());
        p.0.lock().unwrap().line.as_mut().unwrap().last_pulse =
            SystemTime::now() - Duration::from_secs(90);
        p.refresh(id, Instant::now() + Duration::from_secs(5));
        assert_eq!(p.permission(id, true), None);
        assert_eq!(mic.heard(&[5; SAMPLES]), Callback::Retired);
        let mut data = [1; SAMPLES];
        assert_eq!(speaker.play(&mut data), Callback::Retired);
        assert_eq!(data, [0; SAMPLES]);
    }
    #[test]
    fn expired_consent_cannot_be_restored_by_a_late_pulse() {
        let p = Port::default();
        p.open(ID, CHAT);
        p.ready(ID);
        p.0.lock().unwrap().line.as_mut().unwrap().until = Instant::now();
        p.refresh(ID, Instant::now() + Duration::from_secs(3));
        assert!(!p.capture(ID, data()));
        p.incoming(ID, data());
        assert!(p.playback(ID).is_none());
    }
    #[test]
    fn stalled_devices_discard_old_audio() {
        let p = Port::default();
        p.open(ID, CHAT);
        p.ready(ID);
        for n in 0..10 {
            let mut b = data();
            b[0] = n;
            assert!(p.capture(ID, b));
        }
        assert_eq!(p.outgoing(ID).unwrap()[0], 7);
        let mut slot = p.0.lock().unwrap();
        assert!(!p.capture(ID, data()));
        let m = slot.line.as_mut().unwrap();
        for entry in &mut m.sent {
            entry.0 = Instant::now() - 2 * MAX_WAIT;
        }
        drop(slot);
        assert!(p.outgoing(ID).is_none());
    }
}
