//! A separate owner for each direction. Neither OS calls nor UI messages
//! run under the audio lock. A closing device keeps its original permission.
use super::audio::{Callback, Microphone, Port, Speaker};
use crate::link::{CallId, Device};
use std::{
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
use mac::System;
#[cfg(windows)]
mod wasapi;
#[cfg(windows)]
use wasapi::System;

const TICK: Duration = Duration::from_millis(10);
const CLOSE: Duration = Duration::from_secs(2);
const START: Duration = Duration::from_secs(10);
const STALL: Duration = Duration::from_secs(3);

trait Backend {
    type Stream: Stream;

    // Checking without a request must never show a dialog.
    fn permission(&mut self, request: bool) -> Result<(), Device>;
    fn open(&mut self, capture: bool) -> Result<Self::Stream, Device>;
}

trait Stream {
    fn start(&mut self) -> Result<(), Device>;
    // Return true only after a real device buffer, never from priming.
    fn step(&mut self, feed: &mut Feed) -> Result<bool, Device>;
    fn close(self) -> Result<(), Device>;
}

enum Feed {
    Input(Microphone),
    Output(Speaker),
}
impl Feed {
    fn new(port: &Port, call: CallId, capture: bool) -> Option<Self> {
        if capture {
            Microphone::new(port.clone(), call).map(Self::Input)
        } else {
            Speaker::new(port.clone(), call).map(Self::Output)
        }
    }

    fn process(&mut self, samples: &mut [i16]) -> Result<bool, Device> {
        let status = match self {
            Self::Input(m) => m.heard(samples),
            Self::Output(s) => s.play(samples),
        };
        match status {
            Callback::Retired => Err(Device::Off),
            Callback::Busy => Ok(false),
            Callback::Complete | Callback::Empty => Ok(true),
        }
    }
}

#[derive(Clone, Copy)]
struct State {
    device: Device,
    turn: Option<u64>,
    since: Instant,
    started: Option<Instant>,
}
#[derive(Clone)]
struct Owner {
    port: Port,
    call: CallId,
    capture: bool,
    state: Arc<Mutex<State>>,
}

impl Owner {
    fn permit(&self) -> Option<Option<u64>> {
        self.port.permission(self.call, self.capture)
    }

    fn mark(&self, device: Device, turn: Option<u64>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let device = if device == Device::Opening
            && matches!(
                state.device,
                Device::Missing | Device::Denied | Device::Restricted
            ) {
            state.device
        } else {
            device
        };
        if (state.device, state.turn) != (device, turn) {
            *state = State {
                device,
                turn,
                since: Instant::now(),
                started: if turn.is_none() { None } else { state.started },
            };
        }
    }

    fn run(&self, mut system: impl Backend) {
        let mut delay = Duration::from_millis(300);
        let mut next = Instant::now();
        let mut last = None;
        let mut requested = false;
        while let Some(want) = self.permit() {
            if want != last {
                next = Instant::now();
                last = want;
            }
            let Some(turn) = want else {
                self.mark(Device::Off, None);
                thread::sleep(TICK);
                continue;
            };
            if Instant::now() < next {
                thread::sleep(TICK);
                continue;
            }
            if self.capture {
                let permission = system.permission(!requested);
                requested = true;
                if let Err(denial) = permission {
                    self.mark(denial, None);
                    next = Instant::now() + Duration::from_millis(250);
                    continue;
                }
            }
            let Some(mut feed) = Feed::new(&self.port, self.call, self.capture) else {
                continue;
            };
            if self.permit() != Some(Some(turn)) {
                continue;
            }
            self.mark(Device::Opening, Some(turn));
            let result = match system.open(self.capture) {
                Ok(mut stream) => {
                    let result =
                        self.transfer(&mut system, &mut stream, turn, &mut feed, &mut delay);
                    self.mark(Device::Stopping, Some(turn));
                    if stream.close().is_err() {
                        self.mark(Device::Stuck, Some(turn));
                        return;
                    }
                    result
                }
                Err(why) => why,
            };
            self.mark(result, None);
            if result == Device::Stuck {
                return;
            }
            if !matches!(result, Device::Off | Device::Opening) {
                next = Instant::now() + delay;
                delay = (delay * 2).min(Duration::from_secs(5));
            }
        }
        self.mark(Device::Off, None);
    }

    fn transfer(
        &self,
        system: &mut impl Backend,
        stream: &mut impl Stream,
        turn: u64,
        feed: &mut Feed,
        delay: &mut Duration,
    ) -> Device {
        let current = || self.permit() == Some(Some(turn));
        if !current() {
            return Device::Off;
        }
        if self.capture
            && let Err(d) = system.permission(false)
        {
            return d;
        }
        // Publish the start attempt before the last permission check.
        // Cancellation before this point cannot start a physical device.
        self.state.lock().unwrap_or_else(|e| e.into_inner()).started = Some(Instant::now());
        if !current() {
            return Device::Off;
        }
        if let Err(d) = stream.start() {
            return d;
        }
        let mut timeout = Instant::now() + START;
        let mut check = Instant::now();
        while current() {
            if self.capture && Instant::now() >= check {
                if let Err(d) = system.permission(false) {
                    return d;
                }
                check = Instant::now() + Duration::from_millis(500);
            }
            if !current() {
                break;
            }
            if Instant::now() >= timeout {
                return Device::Missing;
            }
            match stream.step(feed) {
                Err(device) => return device,
                Ok(false) => {}
                Ok(true) if current() => {
                    timeout = Instant::now() + STALL;
                    *delay = Duration::from_millis(300);
                    self.mark(Device::On, Some(turn));
                }
                Ok(true) => break,
            }
        }
        Device::Off
    }
}

struct Direction {
    owner: Owner,
    job: Option<JoinHandle<()>>,
    stopping: Option<(Instant, Instant)>,
}

impl Direction {
    fn spawn(
        port: &Port,
        call: CallId,
        capture: bool,
        system: impl Backend + Send + 'static,
    ) -> Self {
        let owner = Owner {
            port: port.clone(),
            call,
            capture,
            state: Arc::new(Mutex::new(State {
                device: Device::Opening,
                turn: None,
                since: Instant::now(),
                started: None,
            })),
        };
        let run = owner.clone();
        let job = thread::Builder::new().spawn(move || run.run(system)).ok();
        Self {
            owner,
            job,
            stopping: None,
        }
    }

    fn state(&self) -> State {
        *self.owner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn status(&mut self) -> Device {
        let Some(job) = &self.job else {
            return Device::Missing;
        };
        let want = self.owner.permit().flatten();
        let state = self.state();
        if state.device == Device::Stuck || (job.is_finished() && state.device != Device::Off) {
            return Device::Stuck;
        }
        if state.device == Device::Stopping || (state.turn.is_some() && state.turn != want) {
            let Some(started) = state.started else {
                // A canceled preparation cannot start the stream. If the
                // device is wanted again, the old open still delays its replacement.
                return match want {
                    None => Device::Off,
                    Some(_) if state.since.elapsed() >= START => Device::Missing,
                    Some(_) => Device::Opening,
                };
            };
            if self.stopping.is_none_or(|(id, _)| id != started) {
                self.stopping = Some((started, Instant::now()));
            }
            return if self
                .stopping
                .is_some_and(|(_, since)| since.elapsed() >= CLOSE)
            {
                Device::Stuck
            } else {
                Device::Stopping
            };
        }
        self.stopping = None;
        if want.is_none() {
            return Device::Off;
        }
        if state.device == Device::Opening && state.since.elapsed() > START {
            return Device::Missing;
        }
        state.device
    }
}

pub(super) struct Devices {
    mic: Direction,
    speaker: Direction,
}

impl Devices {
    pub(super) fn start(port: &Port, call: CallId) -> Self {
        Self {
            mic: Direction::spawn(port, call, true, System),
            speaker: Direction::spawn(port, call, false, System),
        }
    }
    pub(super) fn status(&mut self) -> (Device, Device) {
        (self.mic.status(), self.speaker.status())
    }
    pub(super) fn done(&self) -> bool {
        [&self.mic, &self.speaker]
            .iter()
            .all(|d| d.job.as_ref().is_none_or(|j| j.is_finished()))
    }

    // A thread can exit between the last status sample and the worker's
    // next poll. Keep its handle until the shutdown result has been checked.
    pub(super) fn joined(&self) -> bool {
        self.mic.job.is_none() && self.speaker.job.is_none()
    }

    pub(super) fn finish(&mut self, until: Instant) -> (Device, Device) {
        while !self.done() && Instant::now() < until {
            thread::sleep(TICK);
        }
        (self.mic.closed(), self.speaker.closed())
    }
}
impl Direction {
    fn closed(&mut self) -> Device {
        if self.job.as_ref().is_some_and(|j| j.is_finished()) {
            let job = self.job.take().unwrap();
            if job.join().is_err() {
                return Device::Stuck;
            }
        }
        let state = self.state();
        if state.device == Device::Stuck || state.started.is_some() {
            Device::Stuck
        } else {
            // A pending open can no longer pass the final start check.
            Device::Off
        }
    }
}

#[cfg(test)]
mod tests;
