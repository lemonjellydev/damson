//! Coordinates a call across the authenticated session, UI and device threads.
//! Match local actions by call ID and network events by session token. Close
//! the audio gate before waiting on a peer or driver during local hangup.
use super::devices::Devices;
use super::screen::{Channel, Screens};
use super::{Bond, CallEnd, CallId, CallPhase, CallState, ChatId, Tell, Ticket, Voice, Worker};
use crate::link::Ask;
use crate::link::{Device, Speaking};
use damson_transport::Bulk;
use damson_transport::voice::{CallEvent, CallId as Token};
use std::time::{Duration, Instant};

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(2)
}
pub(super) struct Closing {
    devices: Devices,
    status: (Device, Device),
    until: Instant,
    // A canceled preparation can outlive the final call report. Retain the
    // device owners to prevent a second call from starting in that interval.
    report: Option<(CallId, CallEnd)>,
}

// A failed stop on either path requires a restart even when that thread
// eventually exits. Preserve the affected path across the final sample.
fn closing_status(previous: (Device, Device), current: (Device, Device)) -> (Device, Device) {
    let preserve = |old, new| if old == Device::Stuck { old } else { new };
    (
        preserve(previous.0, current.0),
        preserve(previous.1, current.1),
    )
}

pub(super) struct Media {
    pub(super) state: CallState,
    token: Token,
    screens: Screens,
    crossed: bool,
    devices: Option<Devices>,
    reported: Option<(Device, Device)>,
    speaking: Speaking,
}
impl Media {
    fn matches(&self, chat: ChatId, key: Token) -> bool {
        self.state.chat == chat && self.token == key
    }
    fn remote_end(&self) -> CallEnd {
        if self.crossed {
            return CallEnd::Crossed;
        }
        match self.state.phase {
            CallPhase::Calling => CallEnd::Declined,
            CallPhase::Ringing => CallEnd::Missed,
            _ => CallEnd::Theirs,
        }
    }
}
impl Worker<'_> {
    /// Only dialing or accepting a call reserves bandwidth in other chats.
    /// An unanswered incoming call cannot slow a transfer.
    pub(super) fn in_call_elsewhere(&self, chat: ChatId) -> bool {
        self.media
            .as_ref()
            .is_some_and(|m| m.state.chat != chat && m.state.phase != CallPhase::Ringing)
    }
    /// Files and pictures of all chats use the same uplink. Tell this session
    /// what the others send, so that together they leave room for voice.
    pub(super) fn share_uplink(&mut self, index: usize) {
        if self.media.is_none() {
            return;
        }
        let others = self
            .talks
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index)
            .filter_map(|(_, talk)| talk.session.as_ref())
            .fold(Bulk::default(), |all, session| all.join(session.bulk()));
        if let Some(session) = self.talks[index].session.as_mut() {
            session.share_uplink(others);
        }
    }
    fn show_call(&mut self, chat: ChatId, id: CallId, token: Token, phase: CallPhase) {
        let state = CallState {
            id,
            chat,
            phase,
            voice: Voice::default(),
        };
        self.out.audio.open(id, chat);
        self.clips.ringing();
        self.media = Some(Media {
            state,
            token,
            crossed: false,
            screens: Screens::default(),
            devices: None,
            reported: None,
            speaking: Speaking::default(),
        });
        self.out.emit(Tell::Call(state));
    }
    pub(super) fn call(&mut self, chat: ChatId, ticket: Ticket) {
        let id = CallId::Mine(ticket);
        let i = chat.0 as usize;
        let canceled = self.out.audio.ending(id);
        let busy = self.draining.is_some();
        let unavailable = Tell::CallEnded {
            call: id,
            why: if self.device_fault {
                CallEnd::DeviceStuck
            } else if canceled {
                CallEnd::Mine
            } else if busy {
                CallEnd::AudioBusy
            } else {
                CallEnd::NotConnected
            },
        };
        if self.device_fault
            || busy
            || self.media.is_some()
            || !self.out.audio.permitted(id, chat)
            || !self.online
            || !self
                .profile
                .friends()
                .get(i)
                .is_some_and(|f| f.bond == Some(Bond::Friend) && f.can_connect())
        {
            self.out.audio.discard(id);
            self.out.emit(unavailable);
            return;
        }
        let Some(s) = self.talks[i].session.as_mut() else {
            self.out.audio.discard(id);
            self.out.emit(unavailable);
            return;
        };
        match s.ring(deadline()) {
            Ok(token) => self.show_call(chat, id, token, CallPhase::Calling),
            Err(e) => {
                if !matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Unsupported
                ) {
                    self.disconnect(i);
                }
                self.out.audio.discard(id);
                self.out.emit(unavailable);
            }
        }
    }
    pub(super) fn answer_call(&mut self, id: CallId) {
        let Some(m) = self
            .media
            .as_mut()
            .filter(|m| m.state.id == id && m.state.phase == CallPhase::Ringing)
        else {
            return;
        };
        let i = m.state.chat.0 as usize;
        let Some(s) = self.talks[i].session.as_mut() else {
            return;
        };
        if !self.out.audio.permitted(id, m.state.chat) {
            self.end_call(id);
            return;
        }
        if let Err(e) = s.answer(m.token, deadline()) {
            if e.kind() == std::io::ErrorKind::InvalidInput {
                self.end_call_with(id, CallEnd::Missed);
            } else {
                self.disconnect(i);
            }
            return;
        }
        m.state.phase = CallPhase::Connecting;
        self.out.emit(Tell::Call(m.state));
    }
    pub(super) fn set_voice(&mut self, id: CallId, voice: Voice) {
        let Some(m) = self.media.as_mut().filter(|m| m.state.id == id) else {
            return;
        };
        let Some(next) = self.out.audio.apply(id, voice) else {
            return;
        };
        let i = m.state.chat.0 as usize;
        let Some(control) = self.talks[i]
            .session
            .as_mut()
            .and_then(|s| s.control(m.token).ok())
        else {
            self.disconnect(i);
            return;
        };
        control.deafen(false);
        control.mute(next.muted);
        control.deafen(next.deaf);
        self.clips.deafen(next.deaf);
        m.state.voice = next;
        self.out.emit(Tell::Call(m.state));
    }
    pub(super) fn leave_call(&mut self) {
        if let Some(m) = &self.media {
            let call = m.state.id;
            self.end_call(call);
        }
    }
    pub(super) fn end_call(&mut self, id: CallId) {
        self.end_call_with(id, CallEnd::Mine)
    }
    fn end_call_with(&mut self, id: CallId, why: CallEnd) {
        let Some(mut m) = self.media.take_if(|m| m.state.id == id) else {
            return;
        };
        let chat = m.state.chat.0 as usize;
        let token = m.token;
        // Close both local audio paths first. Send hangup before waiting for device
        // shutdown so a stalled local driver cannot delay remote microphone shutdown.
        let until = deadline();
        self.out.audio.close();
        m.screens = Screens::default();
        let failed = self.talks[chat]
            .session
            .as_mut()
            .is_some_and(|s| s.hang_up(token, until).is_err());
        self.finish_devices(m, why, until);
        if failed {
            self.disconnect(chat);
        }
    }
    pub(super) fn finish_call(&mut self, why: CallEnd) {
        if let Some(m) = self.media.take() {
            let why = if self.out.audio.ending(m.state.id) {
                CallEnd::Mine
            } else {
                why
            };
            self.out.audio.close();
            self.finish_devices(m, why, deadline());
        }
    }
    fn finish_devices(&mut self, m: Media, why: CallEnd, until: Instant) {
        let call = m.state.id;
        self.clips.deafen(false);
        drop(m.screens);
        let Some(mut devices) = m.devices else {
            self.out.emit(Tell::CallEnded { call, why });
            return;
        };
        let (mic, speaker) = closing_status(m.reported.unwrap_or_default(), devices.status());
        let now = Instant::now();
        let pending = [mic, speaker].contains(&Device::Stopping) && now < until;
        let stuck = [mic, speaker].contains(&Device::Stuck);
        self.device_fault |= stuck;
        self.draining = Some(Closing {
            devices,
            status: (mic, speaker),
            until: if pending { until } else { now },
            report: Some((call, why)),
        });
        if pending {
            self.out.emit(Tell::CallClosing(call));
        }
        if pending || stuck {
            self.out.emit(Tell::Sound { call, mic, speaker });
        }
        if !pending {
            self.finish_closing();
        }
    }

    // Only process exit waits for the remaining deadline. During normal
    // operation the worker must still receive and acknowledge messages.
    pub(super) fn finish_closing(&mut self) {
        let Some(mut closing) = self.draining.take() else {
            return;
        };
        let (mic, speaker) = closing_status(closing.status, closing.devices.finish(closing.until));
        let stuck = mic == Device::Stuck || speaker == Device::Stuck;
        self.device_fault |= stuck;
        if let Some((call, why)) = closing.report.take() {
            self.out.emit(Tell::Sound { call, mic, speaker });
            let why = if self.device_fault {
                CallEnd::DeviceStuck
            } else {
                why
            };
            self.out.emit(Tell::CallEnded { call, why });
        }
        if !closing.devices.joined() {
            self.draining = Some(closing);
        }
    }
    pub(super) fn close_audio(&mut self, chat: ChatId) {
        if self.media.as_ref().is_some_and(|m| m.state.chat == chat) {
            self.finish_call(CallEnd::Lost);
        }
    }
    pub(super) fn check_call(&mut self, i: usize) -> bool {
        let Some(s) = self.talks[i].session.as_mut() else {
            return false;
        };
        match s.expire_call(deadline()) {
            Err(_) => {
                self.disconnect(i);
                false
            }
            Ok(Some(token)) => {
                if let Some(m) = self
                    .media
                    .as_ref()
                    .filter(|m| m.matches(ChatId(i as u64), token))
                {
                    let why = if m.crossed {
                        CallEnd::Crossed
                    } else {
                        match m.state.phase {
                            CallPhase::Calling => CallEnd::NoAnswer,
                            CallPhase::Ringing => CallEnd::Missed,
                            _ => CallEnd::Lost,
                        }
                    };
                    self.finish_call(why);
                }
                true
            }
            Ok(None) => true,
        }
    }
    pub(super) fn audio(&mut self, chat: ChatId, event: CallEvent) {
        let i = chat.0 as usize;
        match event {
            CallEvent::Incoming(token) => {
                if self.device_fault
                    || self.draining.is_some()
                    || self.media.is_some()
                    || self.incoming_id == u64::MAX
                {
                    if let Some(s) = self.talks[i].session.as_mut()
                        && s.hang_up(token, deadline()).is_err()
                    {
                        self.disconnect(i);
                    }
                    return;
                }
                self.incoming_id += 1;
                self.show_call(
                    chat,
                    CallId::Theirs(self.incoming_id),
                    token,
                    CallPhase::Ringing,
                );
            }
            CallEvent::Connected(token) => {
                let Some(m) = self.media.as_mut().filter(|m| m.matches(chat, token)) else {
                    return;
                };
                if !self.out.audio.ready(m.state.id) {
                    let id = m.state.id;
                    self.end_call(id);
                    return;
                }
                m.state.phase = CallPhase::Talking;
                m.devices = Some(Devices::start(&self.out.audio, m.state.id));
                self.out.emit(Tell::Call(m.state));
                let available = self.talks[i]
                    .session
                    .as_ref()
                    .is_some_and(|s| s.supports_screen());
                m.screens.connected(m.state.id, available, self.out);
            }
            CallEvent::Screen(token, packet) => {
                if let Some(m) = self.media.as_mut().filter(|m| m.matches(chat, token)) {
                    m.screens.receive(m.state.id, self.out, packet);
                }
            }
            CallEvent::Picture(token, view, data) => {
                if let Some(m) = self.media.as_mut().filter(|m| m.matches(chat, token)) {
                    m.screens.picture(view, data);
                }
            }
            CallEvent::PictureSent(token, took) => {
                if let Some(m) = self.media.as_mut().filter(|m| m.matches(chat, token)) {
                    m.screens.picture_sent(took);
                }
            }
            CallEvent::Playback(token, data) => {
                if let Some(m) = self.media.as_ref().filter(|m| m.matches(chat, token)) {
                    self.out.audio.incoming(m.state.id, data);
                }
            }
            CallEvent::Crossed(token) => {
                if let Some(m) = self.media.as_mut().filter(|m| m.matches(chat, token)) {
                    m.crossed = true;
                }
            }
            CallEvent::NoAnswer(token) => {
                if self.media.as_ref().is_some_and(|m| m.matches(chat, token)) {
                    self.finish_call(CallEnd::NoAnswer);
                }
            }
            CallEvent::Pulse(token, until) => {
                if let Some(m) = self.media.as_ref().filter(|m| m.matches(chat, token)) {
                    self.out.audio.refresh(m.state.id, until);
                }
            }
            CallEvent::Ended(token) => {
                if let Some(m) = self.media.as_ref().filter(|m| m.matches(chat, token)) {
                    self.finish_call(m.remote_end());
                }
            }
            CallEvent::Ignored => {}
        }
    }
    pub(super) fn control_screen(&mut self, call: CallId, ask: Ask) {
        let Some(m) = self
            .media
            .as_mut()
            .filter(|m| m.state.id == call && m.state.phase == CallPhase::Talking)
        else {
            return;
        };
        let index = m.state.chat.0 as usize;
        if let Some(session) = self.talks[index].session.as_mut() {
            let mut channel = Channel {
                call,
                token: m.token,
                session,
                out: self.out,
            };
            if m.screens.command(&mut channel, ask).is_err() {
                self.disconnect(index);
            }
        }
    }

    pub(super) fn pump_audio(&mut self) -> bool {
        if let Some(closing) = &self.draining {
            if !closing.devices.done() {
                if closing.report.is_none() {
                    return false;
                }
                if Instant::now() < closing.until {
                    return true;
                }
            }
            self.finish_closing();
            return false;
        }
        let Some(m) = self.media.as_mut() else {
            return false;
        };
        if self.out.audio.ending(m.state.id) {
            let call = m.state.id;
            self.end_call(call);
            return false;
        }
        if m.state.phase != CallPhase::Talking {
            return false;
        }
        let call = m.state.id;
        if self.out.audio.permission(call, true).is_none() {
            self.end_call_with(call, CallEnd::Lost);
            return false;
        }
        if let Some(devices) = m.devices.as_mut() {
            let (mic, speaker) = devices.status();
            if m.reported != Some((mic, speaker)) {
                m.reported = Some((mic, speaker));
                self.out.emit(Tell::Sound { call, mic, speaker });
            }
            if mic == Device::Stuck || speaker == Device::Stuck {
                self.device_fault = true;
                self.end_call(call);
                return false;
            }
        }
        let now = self.out.audio.speaking(call);
        if m.speaking != now {
            m.speaking = now;
            self.out.emit(Tell::Speaking { call, now });
        }
        if let Some(data) = self.out.audio.outgoing(m.state.id) {
            let i = m.state.chat.0 as usize;
            if let Some(s) = self.talks[i].session.as_mut()
                && s.voice(m.token, data, deadline()).is_err()
            {
                self.disconnect(i);
                return false;
            }
        }
        let index = m.state.chat.0 as usize;
        self.share_uplink(index);
        if let Some(m) = self.media.as_mut()
            && let Some(session) = self.talks[index].session.as_mut()
        {
            let mut channel = Channel {
                call,
                token: m.token,
                session,
                out: self.out,
            };
            if m.screens.pump(&mut channel).is_err() {
                self.disconnect(index);
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::closing_status;
    use crate::link::Device::{Off, On, Stopping, Stuck};

    #[test]
    fn closing_preserves_each_failed_stop_across_hangup() {
        let pending = closing_status((On, Stuck), (Stopping, Off));
        assert_eq!(pending, (Stopping, Stuck));
        assert_eq!(closing_status(pending, (Off, Off)), (Off, Stuck));
        assert_eq!(closing_status(pending, (Stuck, Off)), (Stuck, Stuck));

        let pending = closing_status((On, On), (Stuck, Stopping));
        assert_eq!(closing_status(pending, (Off, Off)), (Stuck, Off));
        assert_eq!(closing_status((Stopping, Stopping), (Off, Off)), (Off, Off));
    }
}
