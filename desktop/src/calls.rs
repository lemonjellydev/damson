//! Tracks the call displayed by the desktop and reconciles local actions with
//! asynchronous worker events. Only the worker starts audio capture, after
//! both participants have agreed to the call.

use crate::link::{Ask, CallEnd, CallId, CallPhase, CallState, ChatId, Device, Voice};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    Live(CallPhase),
    /// Local cancellation, decline or hangup is pending. Keep the call visible
    /// until the worker reports the outcome, since capture may still be active.
    Ending,
    /// The peer or worker ended the call. Keep the final reason visible
    /// after device shutdown unless the local user already hung up.
    Closing,
    Over(CallEnd),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Call {
    pub id: CallId,
    pub chat: ChatId,
    pub stage: Stage,
    /// Delay activation when a new control appears under the pointer. A click
    /// intended for the previous view must not answer or redial a call.
    pub ready: bool,
    /// Whether an incoming call has moved past ringing.
    picked_up: bool,
    /// Last reported device state, independent of the requested mute and deafen settings.
    pub mic: Device,
    pub speaker: Device,
    /// Show a shutdown notice only if the microphone is still stopping after the grace period.
    pub slow: bool,
    /// Worker-confirmed settings, the in-flight request and the latest local selection.
    /// Retain all three so rapid toggles cannot produce a false mute indicator.
    now: Voice,
    asked: Option<Voice>,
    wanted: Voice,
}

impl Call {
    fn new(id: CallId, chat: ChatId, stage: Stage) -> Self {
        Self {
            id,
            chat,
            stage,
            ready: false,
            picked_up: false,
            mic: Device::Off,
            speaker: Device::Off,
            slow: false,
            now: Voice::default(),
            asked: None,
            wanted: Voice::default(),
        }
    }

    pub fn wanted(&self) -> Voice {
        self.wanted
    }
    pub fn live(&self) -> bool {
        !matches!(self.stage, Stage::Over(_))
    }

    /// An unanswered incoming call. A decline or the caller's hangup keeps it
    /// so until the worker reports the end.
    pub fn incoming(&self) -> bool {
        matches!(self.id, CallId::Theirs(_)) && self.live() && !self.picked_up
    }

    /// A failed device shutdown blocks further calls until the process restarts.
    pub fn stuck(&self) -> bool {
        self.stage == Stage::Over(CallEnd::DeviceStuck)
    }

    /// Show mute or deafen only when the worker state, any pending request and
    /// the latest selection all agree. An outstanding unmute can still take effect.
    pub fn voice(&self) -> Voice {
        let asked = self.asked.unwrap_or(self.wanted);
        let all = |of: fn(&Voice) -> bool| of(&self.now) && of(&asked) && of(&self.wanted);
        Voice {
            muted: all(|v| v.muted),
            deaf: all(|v| v.deaf),
        }
    }

    pub fn sounding(&self) -> bool {
        self.stage == Stage::Live(CallPhase::Talking)
    }

    /// Serialize changes so each worker acknowledgment resolves one request.
    fn next(&mut self) -> Option<Ask> {
        if self.asked.is_some() || self.wanted == self.now {
            return None;
        }
        self.asked = Some(self.wanted);
        let (call, voice) = (self.id, self.wanted);
        Some(Ask::SetVoice { call, voice })
    }
}

#[derive(Default)]
pub struct Calls {
    pub now: Option<Call>,
}

impl Calls {
    pub fn live(&self) -> Option<&Call> {
        self.now.as_ref().filter(|c| c.live())
    }

    pub fn free(&self) -> bool {
        !self.now.is_some_and(|c| c.live() || c.stuck())
    }

    /// Reject delayed actions from a previous call, including calls with the same peer.
    fn named(&mut self, id: CallId) -> Option<&mut Call> {
        self.now.as_mut().filter(|c| c.id == id && c.live())
    }

    pub fn start(&mut self, id: CallId, chat: ChatId) {
        self.now = Some(Call::new(id, chat, Stage::Live(CallPhase::Calling)));
    }

    pub fn answer(&mut self, id: CallId) -> Option<Ask> {
        let call = self.named(id)?;
        if call.stage != Stage::Live(CallPhase::Ringing) || !call.ready {
            return None;
        }
        call.stage = Stage::Live(CallPhase::Connecting);
        call.picked_up = true;
        Some(Ask::AnswerCall(id))
    }

    /// Enter `Ending` immediately to prevent repeated hangup commands.
    pub fn end(&mut self, id: CallId) -> Option<Ask> {
        let call = self.named(id)?;
        let ringing = call.stage == Stage::Live(CallPhase::Ringing);
        if matches!(call.stage, Stage::Ending | Stage::Closing) || (ringing && !call.ready) {
            return None;
        }
        call.stage = Stage::Ending;
        Some(Ask::EndCall(id))
    }

    /// Deafen suspends capture without changing the mute preference restored afterward.
    pub fn mute(&mut self, id: CallId) -> Option<Ask> {
        let call = self.named(id).filter(|c| c.sounding())?;
        let voice = call.voice();
        if voice.deaf {
            return None;
        }
        call.wanted.muted = !voice.muted;
        call.next()
    }

    pub fn deafen(&mut self, id: CallId) -> Option<Ask> {
        let call = self.named(id).filter(|c| c.sounding())?;
        call.wanted.deaf = !call.voice().deaf;
        call.next()
    }

    /// Dismiss a completed call while retaining any unresolved device warning.
    pub fn close(&mut self, id: CallId) {
        self.now.take_if(|c| c.id == id && !c.live() && !c.stuck());
    }

    /// Ignore activation timers from earlier calls or phases.
    pub fn arm(&mut self, id: CallId, stage: Stage) {
        if let Some(call) = self.now.as_mut()
            && (call.id, call.stage) == (id, stage)
        {
            call.ready = true;
        }
    }

    /// Submit any changes made while the previous request was in flight.
    pub fn next(&mut self) -> Option<Ask> {
        self.now.as_mut().filter(|c| c.sounding())?.next()
    }

    /// Show the notice only if capture is still stopping for this call.
    pub fn linger(&mut self, id: CallId) {
        if let Some(call) = self.named(id) {
            call.slow = call.mic == Device::Stopping;
        }
    }

    pub fn hear(&mut self, state: CallState) {
        if self.now.is_some_and(|c| c.stuck()) {
            return;
        }
        let stage = Stage::Live(state.phase);
        let call = match &mut self.now {
            Some(call) if call.id == state.id => call,
            // A state update for a different call ID replaces the displayed call.
            now => now.insert(Call::new(state.id, state.chat, stage)),
        };
        call.now = state.voice;
        call.picked_up |= state.phase != CallPhase::Ringing;
        call.asked.take_if(|asked| *asked == state.voice);
        // A queued ringing event can arrive after the user answers. Neither that
        // event nor a delayed phase update may undo a local hangup.
        let answered = call.stage == Stage::Live(CallPhase::Connecting);
        let old = answered && state.phase == CallPhase::Ringing;
        if !matches!(call.stage, Stage::Ending | Stage::Closing) && !old {
            call.stage = stage;
        }
    }

    pub fn closing(&mut self, id: CallId) -> bool {
        let Some(call) = self.named(id) else {
            return false;
        };
        if !matches!(call.stage, Stage::Live(_)) {
            return false;
        }
        call.stage = Stage::Closing;
        true
    }

    /// Device reports update the indicators independently of call signaling.
    pub fn hear_sound(&mut self, id: CallId, mic: Device, speaker: Device) -> bool {
        let Some(call) = self.named(id) else {
            return false;
        };
        let news = (call.mic, call.speaker) != (mic, speaker);
        (call.mic, call.speaker) = (mic, speaker);
        call.slow &= mic == Device::Stopping;
        news
    }

    /// If the worker exits during a device failure, preserve the restart warning.
    pub fn lose(&mut self) {
        if let Some(call) = &mut self.now
            && [call.mic, call.speaker].contains(&Device::Stuck)
        {
            call.stage = Stage::Over(CallEnd::DeviceStuck);
        }
        self.now.take_if(|c| !c.stuck());
    }

    pub fn hear_end(&mut self, id: CallId, why: CallEnd) -> bool {
        let Some(call) = self.named(id) else {
            return false;
        };
        let mine = why == CallEnd::Mine || call.stage == Stage::Ending;
        if mine && why != CallEnd::DeviceStuck {
            self.now = None;
        } else {
            (call.stage, call.ready) = (Stage::Over(why), false);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::Ticket;
    use CallPhase::{Calling, Connecting, Ringing, Talking};

    const FRIEND: ChatId = ChatId(1);
    const FIRST: CallId = CallId::Theirs(1);
    const SECOND: CallId = CallId::Theirs(2);

    fn voice(muted: bool, deaf: bool) -> Voice {
        Voice { muted, deaf }
    }

    fn state(id: CallId, phase: CallPhase, voice: Voice) -> CallState {
        CallState {
            id,
            chat: FRIEND,
            phase,
            voice,
        }
    }

    fn heard(id: CallId, phase: CallPhase) -> Calls {
        let mut calls = Calls::default();
        calls.hear(state(id, phase, Voice::default()));
        calls
    }

    fn stage(calls: &Calls) -> Stage {
        calls.now.unwrap().stage
    }

    #[test]
    fn only_a_settled_button_answers_and_only_once() {
        let mut calls = heard(FIRST, Ringing);
        assert!(calls.answer(FIRST).is_none() && calls.end(FIRST).is_none());
        // A previous call's activation timer cannot enable this call's controls.
        calls.arm(SECOND, Stage::Live(Ringing));
        calls.arm(FIRST, Stage::Over(CallEnd::Missed));
        assert!(calls.answer(FIRST).is_none());
        calls.arm(FIRST, Stage::Live(Ringing));
        assert!(calls.mute(FIRST).is_none() && calls.deafen(FIRST).is_none());
        assert!(calls.answer(FIRST) == Some(Ask::AnswerCall(FIRST)));
        assert!(calls.answer(FIRST).is_none());
        // Simulate a ringing event queued before the worker received the answer.
        calls.hear(state(FIRST, Ringing, Voice::default()));
        assert_eq!(stage(&calls), Stage::Live(Connecting));
        assert!(calls.answer(FIRST).is_none());
        assert!(calls.mute(FIRST).is_none(), "there is no sound yet");
    }

    #[test]
    fn a_call_is_incoming_until_it_is_answered_or_over() {
        let incoming = |calls: &Calls| calls.now.is_some_and(|c| c.incoming());
        let ringing = || {
            let mut calls = heard(FIRST, Ringing);
            calls.arm(FIRST, Stage::Live(Ringing));
            calls
        };
        assert!(incoming(&ringing()));
        let mut answered = ringing();
        assert!(answered.answer(FIRST).is_some() && !incoming(&answered));
        assert!(answered.end(FIRST).is_some() && !incoming(&answered));
        let mut declined = ringing();
        assert!(declined.end(FIRST).is_some() && incoming(&declined));
        assert!(declined.hear_end(FIRST, CallEnd::Mine) && !incoming(&declined));
        let mut missed = ringing();
        assert!(missed.closing(FIRST) && incoming(&missed));
        assert!(missed.hear_end(FIRST, CallEnd::Missed) && !incoming(&missed));
        for phase in [Connecting, Talking] {
            assert!(!incoming(&heard(FIRST, phase)), "{phase:?}");
        }
        assert!(!incoming(&heard(CallId::Mine(Ticket(1)), Calling)));
    }

    #[test]
    fn nothing_but_a_ringing_call_is_answered() {
        for phase in [Calling, Connecting, Talking] {
            let mut calls = heard(FIRST, phase);
            calls.arm(FIRST, Stage::Live(phase));
            assert!(calls.answer(FIRST).is_none(), "{phase:?}");
        }
    }

    #[test]
    fn a_button_of_another_call_does_nothing() {
        for phase in [Ringing, Talking] {
            let mut calls = heard(FIRST, phase);
            assert!(calls.hear_end(FIRST, CallEnd::Theirs));
            calls.hear(state(SECOND, phase, Voice::default()));
            calls.arm(SECOND, Stage::Live(phase));
            let before = calls.now;
            assert!(calls.answer(FIRST).is_none() && calls.end(FIRST).is_none());
            assert!(calls.mute(FIRST).is_none() && calls.deafen(FIRST).is_none());
            calls.close(FIRST);
            assert!(!calls.hear_end(FIRST, CallEnd::Lost));
            assert_eq!(calls.now, before);
            assert!(calls.hear_end(SECOND, CallEnd::Theirs));
            calls.close(FIRST);
            assert!(calls.now.is_some());
        }
        // Incoming and outgoing IDs have separate number spaces.
        let mut calls = heard(CallId::Mine(Ticket(1)), Talking);
        assert!(calls.end(FIRST).is_none());
    }

    #[test]
    fn my_wish_to_end_it_stands_in_every_phase() {
        for phase in [Calling, Ringing, Connecting, Talking] {
            let mut calls = heard(FIRST, phase);
            calls.arm(FIRST, Stage::Live(phase));
            assert!(calls.end(FIRST) == Some(Ask::EndCall(FIRST)), "{phase:?}");
            assert!(calls.end(FIRST).is_none());
            // The remote answer races with local cancellation.
            calls.hear(state(FIRST, Talking, Voice::default()));
            assert_eq!(stage(&calls), Stage::Ending);
            assert!(calls.live().is_some(), "the microphone can still be open");
            assert!(calls.mute(FIRST).is_none());
            assert!(calls.hear_end(FIRST, CallEnd::Theirs));
            assert_eq!(calls.now, None);
        }
    }

    #[test]
    fn what_i_did_not_end_stays_until_i_close_it() {
        let mut calls = heard(FIRST, Ringing);
        calls.arm(FIRST, Stage::Live(Ringing));
        calls.close(FIRST);
        assert!(calls.live().is_some(), "closing never ends a call");
        assert!(calls.hear_end(FIRST, CallEnd::Missed));
        assert_eq!(stage(&calls), Stage::Over(CallEnd::Missed));
        assert!(!calls.now.unwrap().ready, "its buttons are new again");
        assert!(calls.live().is_none() && calls.end(FIRST).is_none());
        assert!(!calls.hear_end(FIRST, CallEnd::Lost), "said once");
        assert_eq!(stage(&calls), Stage::Over(CallEnd::Missed));
        calls.close(FIRST);
        assert_eq!(calls.now, None);
    }

    /// Exhaustively interleave toggles and ordered worker responses for up to seven steps.
    #[test]
    fn the_window_never_claims_more_privacy_than_there_is() {
        const STEPS: u32 = 7;
        for mut plan in 0..4_u32.pow(STEPS) {
            let mut calls = heard(FIRST, Talking);
            let (mut real, mut asks) = (Voice::default(), Vec::new());
            // Model the latest local selections independently of the worker.
            let mut switches = Voice::default();
            for _ in 0..STEPS {
                let seen = calls.now.unwrap().voice();
                match plan % 4 {
                    0 => {
                        if !seen.deaf {
                            switches.muted = !seen.muted;
                        }
                        asks.extend(calls.mute(FIRST));
                    }
                    1 => {
                        switches.deaf = !seen.deaf;
                        asks.extend(calls.deafen(FIRST));
                    }
                    2 if !asks.is_empty() => {
                        let Ask::SetVoice { call, voice } = asks.remove(0) else {
                            panic!("nothing else is asked")
                        };
                        assert_eq!(call, FIRST);
                        real = voice;
                        calls.hear(state(FIRST, Talking, real));
                        asks.extend(calls.next());
                    }
                    // An unrelated device report must not acknowledge a pending settings change.
                    _ => {
                        calls.hear(state(FIRST, Talking, real));
                        calls.hear_sound(FIRST, Device::Stuck, Device::Missing);
                        asks.extend(calls.next());
                    }
                }
                plan /= 4;
                assert!(asks.len() < 2, "one order at a time");
                let seen = calls.now.unwrap().voice();
                let mut ahead = asks.iter().map(|ask| match ask {
                    Ask::SetVoice { voice, .. } => *voice,
                    _ => panic!("nothing else is asked"),
                });
                let ahead = ahead.next().unwrap_or(real);
                assert!(!seen.muted || (real.muted && ahead.muted));
                assert!(!seen.deaf || (real.deaf && ahead.deaf));
                // Disabling either privacy control must clear its indicator immediately.
                assert!(!seen.muted || switches.muted);
                assert!(!seen.deaf || switches.deaf);
            }
            while let Some(Ask::SetVoice { voice, .. }) = asks.pop() {
                calls.hear(state(FIRST, Talking, voice));
                asks.extend(calls.next());
            }
            assert_eq!(calls.now.unwrap().voice(), switches);
        }
    }

    #[test]
    fn deafening_keeps_the_microphone_setting() {
        for muted in [false, true] {
            let mut calls = heard(FIRST, Talking);
            if muted {
                assert!(calls.mute(FIRST).is_some());
                calls.hear(state(FIRST, Talking, voice(true, false)));
            }
            for deaf in [true, false] {
                let (call, voice) = (FIRST, voice(muted, deaf));
                assert!(calls.deafen(FIRST) == Some(Ask::SetVoice { call, voice }));
                calls.hear(state(FIRST, Talking, voice));
                assert_eq!(calls.now.unwrap().voice(), voice);
                assert!(!deaf || calls.mute(FIRST).is_none());
            }
        }
    }

    #[test]
    fn a_new_call_starts_with_both_off() {
        let mut calls = heard(FIRST, Talking);
        assert!(calls.deafen(FIRST).is_some());
        calls.hear(state(FIRST, Talking, voice(false, true)));
        assert!(calls.now.unwrap().voice().deaf);
        calls.hear_end(FIRST, CallEnd::Lost);
        calls.start(SECOND, FRIEND);
        assert_eq!(calls.now.unwrap().voice(), Voice::default());
        calls.hear(state(SECOND, Talking, Voice::default()));
        assert!(calls.next().is_none(), "nothing is left from the last call");
    }

    const DEVICES: [Device; 9] = [
        Device::Off,
        Device::Asking,
        Device::Opening,
        Device::On,
        Device::Denied,
        Device::Restricted,
        Device::Missing,
        Device::Stopping,
        Device::Stuck,
    ];

    #[test]
    fn news_about_the_devices_changes_nothing_else() {
        for phase in [Calling, Ringing, Connecting, Talking] {
            for (mic, speaker) in DEVICES.iter().flat_map(|m| DEVICES.map(|s| (*m, s))) {
                let mut calls = heard(FIRST, phase);
                let before = calls.now.unwrap();
                let news = (mic, speaker) != (Device::Off, Device::Off);
                assert_eq!(calls.hear_sound(FIRST, mic, speaker), news);
                assert!(!calls.hear_sound(FIRST, mic, speaker), "said once");
                assert!(calls.next().is_none(), "it asks for nothing");
                let after = calls.now.unwrap();
                assert_eq!((after.mic, after.speaker), (mic, speaker));
                let (mic, speaker) = (before.mic, before.speaker);
                assert_eq!(
                    Call {
                        mic,
                        speaker,
                        ..after
                    },
                    before
                );
            }
        }
    }

    #[test]
    fn without_a_microphone_the_switches_still_work() {
        for mic in [Device::Denied, Device::Restricted, Device::Missing] {
            let mut calls = heard(FIRST, Talking);
            assert!(calls.hear_sound(FIRST, mic, Device::On));
            assert!(calls.mute(FIRST).is_some());
            calls.hear(state(FIRST, Talking, voice(true, false)));
            assert!(calls.hear_sound(FIRST, Device::Off, Device::On));
            assert!(calls.now.unwrap().voice().muted);
            assert!(calls.deafen(FIRST).is_some());
            calls.hear(state(FIRST, Talking, voice(true, true)));
            assert!(calls.end(FIRST) == Some(Ask::EndCall(FIRST)));
        }
    }

    #[test]
    fn late_news_of_another_call_is_ignored() {
        let (on, bad) = (Device::On, Device::Stuck);
        assert!(!Calls::default().hear_sound(FIRST, bad, bad));
        let mut calls = heard(FIRST, Talking);
        assert!(calls.hear_sound(FIRST, on, on));
        assert!(calls.hear_end(FIRST, CallEnd::Theirs));
        let over = calls.now;
        assert!(!calls.hear_sound(FIRST, bad, bad), "it is over");
        assert_eq!(calls.now, over);
        calls.hear(state(SECOND, Talking, Voice::default()));
        let new = calls.now.unwrap();
        assert_eq!((new.mic, new.speaker), (Device::Off, Device::Off));
        assert!(!calls.hear_sound(FIRST, bad, bad));
        // The same numeric ID in the opposite direction identifies a different call.
        assert!(!calls.hear_sound(CallId::Mine(Ticket(2)), bad, bad));
        assert_eq!(calls.now, Some(new));
    }

    #[test]
    fn only_a_slow_microphone_lingers() {
        let slow = |calls: &Calls| calls.now.unwrap().slow;
        let mut calls = heard(FIRST, Talking);
        calls.hear_sound(FIRST, Device::On, Device::Stopping);
        calls.linger(FIRST);
        assert!(!slow(&calls), "the microphone isn't closing");
        calls.hear_sound(FIRST, Device::Stopping, Device::On);
        assert!(!slow(&calls), "it has just begun");
        calls.linger(SECOND);
        assert!(!slow(&calls), "that was about another call");
        calls.linger(FIRST);
        assert!(slow(&calls));
        calls.hear_sound(FIRST, Device::Stopping, Device::Stopping);
        assert!(slow(&calls), "the speaker says nothing about it");
        for mic in DEVICES.into_iter().filter(|d| *d != Device::Stopping) {
            let mut calls = Calls { now: calls.now };
            calls.hear_sound(FIRST, mic, Device::On);
            assert!(!slow(&calls), "{mic:?}");
            calls.linger(FIRST);
            assert!(!slow(&calls), "{mic:?} came before the time was up");
        }
    }

    /// Local hangup must preserve a warning about potentially active capture.
    #[test]
    fn a_stuck_device_stays_until_the_program_ends() {
        for (phase, hang_up) in [(Connecting, true), (Talking, false), (Talking, true)] {
            let mut calls = heard(FIRST, phase);
            calls.arm(FIRST, Stage::Live(phase));
            if hang_up {
                assert!(calls.end(FIRST).is_some());
            }
            calls.hear_sound(FIRST, Device::Stuck, Device::Off);
            assert!(!calls.free());
            assert!(calls.hear_end(FIRST, CallEnd::DeviceStuck));
            let stuck = calls.now.unwrap();
            assert!(stuck.stuck() && !stuck.live() && stuck.mic == Device::Stuck);
            // Neither dismissal nor subsequent events can clear the restart requirement.
            calls.close(FIRST);
            assert!(!calls.hear_end(FIRST, CallEnd::Mine));
            assert!(!calls.hear_sound(FIRST, Device::Off, Device::Off));
            for id in [FIRST, SECOND] {
                calls.hear(state(id, Talking, Voice::default()));
                calls.hear(state(id, Ringing, Voice::default()));
                assert!(calls.answer(id).is_none() && calls.end(id).is_none());
                assert!(calls.mute(id).is_none() && calls.deafen(id).is_none());
            }
            calls.lose();
            assert_eq!(calls.now, Some(stuck));
            assert!(!calls.free());
        }
    }

    #[test]
    fn other_ends_make_room_for_the_next_call() {
        assert!(Calls::default().free());
        for why in [
            CallEnd::Mine,
            CallEnd::Theirs,
            CallEnd::Missed,
            CallEnd::Declined,
            CallEnd::NoAnswer,
            CallEnd::Crossed,
            CallEnd::NotConnected,
            CallEnd::Lost,
        ] {
            let mut calls = heard(FIRST, Talking);
            assert!(!calls.free());
            assert!(calls.hear_end(FIRST, why));
            assert!(calls.free(), "{why:?}");
            calls.close(FIRST);
            assert_eq!(calls.now, None);
        }
    }

    #[test]
    fn without_core_only_a_stuck_device_stays() {
        for (mic, speaker, stays) in [
            (Device::On, Device::On, false),
            (Device::Stopping, Device::Off, false),
            (Device::Stuck, Device::Off, true),
            (Device::Off, Device::Stuck, true),
        ] {
            let mut calls = heard(FIRST, Talking);
            calls.hear_sound(FIRST, mic, speaker);
            calls.lose();
            assert_eq!(
                calls.now.is_some_and(|c| c.stuck()),
                stays,
                "{mic:?} {speaker:?}"
            );
            assert_eq!(calls.now.is_some(), stays, "{mic:?} {speaker:?}");
        }
    }
}
