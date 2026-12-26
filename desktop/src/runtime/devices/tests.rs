use super::*;
use crate::link::{Ask, ChatId, Voice};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

const ID: CallId = CallId::Theirs(4);
const CHAT: ChatId = ChatId(0);

#[derive(Default)]
struct Driver {
    asking: AtomicBool,
    denied: AtomicBool,
    opens: AtomicUsize,
    starts: AtomicUsize,
    steps: AtomicUsize,
    closes: AtomicUsize,
    prompts: AtomicUsize,
    opening: AtomicBool,
    closing: AtomicBool,
    fail_close: AtomicBool,
    fail_start: AtomicBool,
    stalled: AtomicBool,
}
#[derive(Clone, Default)]
struct Platform(Arc<Driver>);

fn wait_until(mut condition: impl FnMut() -> bool) {
    let stop = Instant::now() + Duration::from_secs(3);
    while !condition() {
        assert!(Instant::now() < stop, "device did not reach expected state");
        thread::sleep(Duration::from_millis(2));
    }
}

impl Backend for Platform {
    type Stream = Self;
    fn permission(&mut self, ask: bool) -> Result<(), Device> {
        if self.0.denied.load(SeqCst) {
            return Err(Device::Denied);
        }
        if self.0.asking.load(SeqCst) {
            if ask {
                self.0.prompts.fetch_add(1, SeqCst);
            }
            return Err(Device::Asking);
        }
        Ok(())
    }
    fn open(&mut self, _capture: bool) -> Result<Self, Device> {
        self.0.opens.fetch_add(1, SeqCst);
        wait_until(|| !self.0.opening.load(SeqCst));
        Ok(self.clone())
    }
}
impl Stream for Platform {
    fn start(&mut self) -> Result<(), Device> {
        self.0.starts.fetch_add(1, SeqCst);
        if self.0.fail_start.load(SeqCst) {
            return Err(Device::Missing);
        }
        Ok(())
    }
    fn step(&mut self, feed: &mut Feed) -> Result<bool, Device> {
        thread::sleep(Duration::from_millis(4));
        self.0.steps.fetch_add(1, SeqCst);
        if self.0.stalled.load(SeqCst) {
            return Ok(false);
        }
        feed.process(&mut [53; 160])
    }
    fn close(self) -> Result<(), Device> {
        wait_until(|| !self.0.closing.load(SeqCst));
        self.0.closes.fetch_add(1, SeqCst);
        if self.0.fail_close.load(SeqCst) {
            return Err(Device::Stuck);
        }
        Ok(())
    }
}

struct Call {
    port: Port,
    mic: Arc<Driver>,
    output: Arc<Driver>,
}
impl Call {
    fn new() -> Self {
        let port = Port::default();
        port.open(ID, CHAT);
        assert!(port.ready(ID));
        Self {
            port,
            mic: Arc::default(),
            output: Arc::default(),
        }
    }
    fn devices(&self) -> Devices {
        Devices {
            mic: Direction::spawn(&self.port, ID, true, Platform(self.mic.clone())),
            speaker: Direction::spawn(&self.port, ID, false, Platform(self.output.clone())),
        }
    }
    fn mute(&self, muted: bool) {
        let v = Voice { muted, deaf: false };
        self.port.hold(ID, v);
        self.port.apply(ID, v).unwrap();
    }
}
impl Drop for Call {
    fn drop(&mut self) {
        self.port.close();
        for d in [&self.mic, &self.output] {
            d.opening.store(false, SeqCst);
            d.closing.store(false, SeqCst);
        }
    }
}

#[test]
fn a_delayed_grant_cannot_open_an_ended_call() {
    let c = Call::new();
    c.mic.asking.store(true, SeqCst);
    let mut devices = c.devices();
    wait_until(|| devices.status() == (Device::Asking, Device::On));
    c.port.stop_if_needed(&Ask::EndCall(ID));
    c.mic.asking.store(false, SeqCst);
    assert_eq!(
        devices.finish(Instant::now() + CLOSE),
        (Device::Off, Device::Off)
    );
    assert_eq!(c.mic.opens.load(SeqCst), 0);
    assert_eq!(c.mic.prompts.load(SeqCst), 1);
}
#[test]
fn canceled_preparation_does_not_report_active_capture() {
    let c = Call::new();
    c.mic.opening.store(true, SeqCst);
    let mut devices = c.devices();
    wait_until(|| c.mic.opens.load(SeqCst) == 1);
    c.mute(true);
    assert_eq!(devices.status().0, Device::Off);
    c.mute(false);
    assert_eq!(devices.status().0, Device::Opening);
    devices.mic.owner.state.lock().unwrap().since = Instant::now() - START;
    assert_eq!(devices.status().0, Device::Missing);
    assert_eq!(c.mic.starts.load(SeqCst), 0);
    c.port.close();
    c.mic.opening.store(false, SeqCst);
    assert_eq!(
        devices.finish(Instant::now() + CLOSE),
        (Device::Off, Device::Off)
    );
    assert_eq!(c.mic.starts.load(SeqCst), 0);
}

#[test]
fn an_old_open_cannot_start_after_mute_and_unmute() {
    let c = Call::new();
    c.mic.opening.store(true, SeqCst);
    let mut devices = c.devices();
    wait_until(|| c.mic.opens.load(SeqCst) == 1);
    c.mute(true);
    c.mute(false);
    assert_eq!(devices.status().0, Device::Opening);
    assert_eq!(c.mic.starts.load(SeqCst), 0);
    c.mic.opening.store(false, SeqCst);
    wait_until(|| devices.status().0 == Device::On);
    assert_eq!(c.mic.closes.load(SeqCst), 1);
    assert_eq!(c.mic.opens.load(SeqCst), 2);
    assert_eq!(c.mic.starts.load(SeqCst), 1);
    c.port.close();
    assert_eq!(
        devices.finish(Instant::now() + CLOSE),
        (Device::Off, Device::Off)
    );
}
#[test]
fn microphone_stops_even_when_output_is_blocked() {
    for opening in [true, false] {
        let c = Call::new();
        c.output.opening.store(opening, SeqCst);
        c.output.closing.store(!opening, SeqCst);
        let mut devices = c.devices();
        wait_until(|| devices.status().0 == Device::On && c.output.opens.load(SeqCst) == 1);
        c.port.stop_if_needed(&Ask::GoOffline);
        wait_until(|| c.mic.closes.load(SeqCst) == 1);
        assert!(c.port.outgoing(ID).is_none());
        assert_eq!(c.output.closes.load(SeqCst), 0);
        c.output.opening.store(false, SeqCst);
        c.output.closing.store(false, SeqCst);
        assert_eq!(
            devices.finish(Instant::now() + CLOSE),
            (Device::Off, Device::Off)
        );
    }
}
#[test]
fn permission_withdrawal_stops_an_active_device() {
    let c = Call::new();
    let mut devices = c.devices();
    wait_until(|| devices.status().0 == Device::On);
    c.mic.denied.store(true, SeqCst);
    wait_until(|| devices.status().0 == Device::Denied);
    assert_eq!(c.mic.closes.load(SeqCst), 1);
    assert_eq!(devices.status().1, Device::On);
    c.port.close();
    assert_eq!(
        devices.finish(Instant::now() + CLOSE),
        (Device::Off, Device::Off)
    );
}
#[test]
fn failed_close_stays_visible_and_prevents_reopening() {
    let c = Call::new();
    c.mic.fail_close.store(true, SeqCst);
    let mut devices = c.devices();
    wait_until(|| devices.status().0 == Device::On);
    c.mute(true);
    wait_until(|| devices.status().0 == Device::Stuck);
    c.mute(false);
    assert_eq!(devices.status().0, Device::Stuck);
    c.port.close();
    assert_eq!(
        devices.finish(Instant::now() + CLOSE),
        (Device::Stuck, Device::Off)
    );
    assert_eq!(c.mic.opens.load(SeqCst), 1);
}
#[test]
fn neither_priming_nor_a_failed_start_counts_as_sound() {
    let c = Call::new();
    c.output.stalled.store(true, SeqCst);
    c.mic.fail_start.store(true, SeqCst);
    let mut devices = c.devices();
    wait_until(|| devices.status().0 == Device::Missing && c.output.starts.load(SeqCst) == 1);
    wait_until(|| c.output.steps.load(SeqCst) >= 2);
    assert_eq!(devices.status().1, Device::Opening);
    c.output.stalled.store(false, SeqCst);
    wait_until(|| devices.status().1 == Device::On);
    c.port.close();
    assert_eq!(
        devices.finish(Instant::now() + CLOSE),
        (Device::Off, Device::Off)
    );
}
#[test]
fn an_unconfirmed_stop_is_never_reported_as_closed() {
    let c = Call::new();
    c.mic.closing.store(true, SeqCst);
    let mut devices = c.devices();
    wait_until(|| devices.status().0 == Device::On);
    c.port.close();
    wait_until(|| devices.status().0 == Device::Stopping);
    assert!(c.port.outgoing(ID).is_none());
    devices.mic.stopping = Some((devices.mic.state().started.unwrap(), Instant::now() - CLOSE));
    assert_eq!(devices.status().0, Device::Stuck);
    c.mic.closing.store(false, SeqCst);
    assert_eq!(
        devices.finish(Instant::now() + CLOSE),
        (Device::Off, Device::Off)
    );
    assert_eq!(c.mic.closes.load(SeqCst), 1);
}
#[test]
fn two_stops_do_not_share_a_deadline() {
    let c = Call::new();
    let mut devices = c.devices();
    wait_until(|| devices.status().0 == Device::On);
    c.mute(true);
    wait_until(|| c.mic.closes.load(SeqCst) == 1);
    c.mute(false);
    wait_until(|| c.mic.starts.load(SeqCst) == 2);
    c.mic.closing.store(true, SeqCst);
    c.mute(true);
    wait_until(|| devices.mic.state().device == Device::Stopping);
    devices.mic.stopping = Some((Instant::now() - CLOSE, Instant::now() - CLOSE));
    assert_eq!(devices.status().0, Device::Stopping);
    c.mic.closing.store(false, SeqCst);
    c.port.close();
    assert_eq!(
        devices.finish(Instant::now() + CLOSE),
        (Device::Off, Device::Off)
    );
}
#[test]
fn slow_preparation_after_cancel_never_started_a_device() {
    let c = Call::new();
    c.mic.opening.store(true, SeqCst);
    let mut devices = c.devices();
    wait_until(|| c.mic.opens.load(SeqCst) == 1);
    c.mute(true);
    devices.mic.stopping = Some((Instant::now() - CLOSE, Instant::now() - CLOSE));
    assert_ne!(devices.status().0, Device::Stuck);
    c.port.close();
    wait_until(|| devices.speaker.job.as_ref().unwrap().is_finished());
    assert_eq!(devices.finish(Instant::now()), (Device::Off, Device::Off));
    assert!(!devices.done());
    assert!(!devices.joined());
    c.mic.opening.store(false, SeqCst);
    assert_eq!(
        devices.finish(Instant::now() + CLOSE),
        (Device::Off, Device::Off)
    );
    assert!(devices.joined());
    assert_eq!(c.mic.starts.load(SeqCst), 0);
}

#[test]
fn failed_playback_cleanup_does_not_blame_the_microphone() {
    let c = Call::new();
    c.output.fail_close.store(true, SeqCst);
    let mut devices = c.devices();
    wait_until(|| devices.status() == (Device::On, Device::On));
    c.port.close();
    assert_eq!(
        devices.finish(Instant::now() + CLOSE),
        (Device::Off, Device::Stuck)
    );
}
