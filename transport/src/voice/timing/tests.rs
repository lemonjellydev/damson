use super::super::*;
use super::{ANSWER_INTERVAL, MAX_EXTRA_MS, ROUND_MS};
use damson_core::voice::SAMPLES;
use std::collections::VecDeque;
use std::ops::Range;

const BLOCK: u64 = 20;
const EXTRA: u64 = MAX_EXTRA_MS as u64;

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

/// One direction of an ordered stream. It changes to a relay after an outage.
#[derive(Clone)]
struct Route {
    direct: u64,
    outage: Range<u64>,
    /// The relay can stall as well.
    second: Range<u64>,
    relay: u64,
    /// Bytes each second on the relay.
    rate: u64,
}
impl Route {
    fn steady(delay: u64) -> Self {
        Self {
            direct: delay,
            outage: 0..0,
            second: 0..0,
            relay: delay,
            rate: u64::MAX / 1000,
        }
    }
    fn relay(outage: Range<u64>, relay: u64, rate: u64) -> Self {
        Self {
            direct: 5,
            outage,
            second: 0..0,
            relay,
            rate,
        }
    }
}
struct Path {
    route: Route,
    queue: VecDeque<(u64, Packet)>,
    flying: VecDeque<(u64, u64, Packet)>,
    bytes: u64,
    /// Packets per round trip, which double after an outage.
    window: usize,
    room: usize,
    round: u64,
}
impl Path {
    fn new(route: Route) -> Self {
        Self {
            route,
            queue: VecDeque::new(),
            flying: VecDeque::new(),
            bytes: 0,
            window: 9,
            room: 0,
            round: 0,
        }
    }
    fn step(&mut self, now: u64) {
        let r = &self.route;
        if r.outage.contains(&now) || r.second.contains(&now) {
            return;
        }
        let relay = !r.outage.is_empty() && now >= r.outage.end;
        if relay {
            if now >= self.round {
                self.window = (2 * self.window).min(4000);
                self.room = self.window;
                self.round = now + 2 * r.relay;
            }
            self.bytes = (self.bytes + r.rate).min(3_000_000);
        }
        let delay = if relay { r.relay } else { r.direct };
        while let Some((_, packet)) = self.queue.front() {
            // Estimated relay frame costs in thousandths of a byte.
            let size = if matches!(packet, Packet::Timed { .. }) {
                790_000
            } else {
                150_000
            };
            if relay {
                if self.room == 0 || self.bytes < size {
                    return;
                }
                self.room -= 1;
                self.bytes -= size;
            }
            let (spoken, packet) = self.queue.pop_front().unwrap();
            self.flying.push_back((now + delay, spoken, packet));
        }
    }
}

struct End {
    calls: Calls,
    id: CallId,
    wire: u128,
    path: Path,
    connected: bool,
    spoken: usize,
    pulses: Vec<u64>,
    /// Arrival and age of each block that would be played.
    heard: Vec<(u64, u64)>,
}
impl End {
    fn call(&mut self) -> &mut Call {
        self.calls.active(self.id).unwrap()
    }
    fn send(&mut self, spoken: u64, packet: Packet) {
        if matches!(packet, Packet::TimedPulse { .. }) {
            self.pulses.push(spoken);
        }
        self.path.queue.push_back((spoken, packet));
    }
    /// The same order as in `Session`.
    fn accept(&mut self, start: Instant, now: u64, spoken: u64, packet: Packet) {
        let at = start + ms(now);
        let (event, reply) = self.calls.receive(self.wire, packet, at).unwrap();
        if let Some(reply) = reply {
            self.send(now, reply);
        }
        match event {
            CallEvent::Connected(_) => {
                self.connected = true;
                let first = self.call().timing.pulse(at);
                self.send(now, first);
            }
            CallEvent::Playback(..) => self.heard.push((now, now - spoken)),
            _ => {}
        }
    }
    fn work(&mut self, start: Instant, now: u64, speaks: bool) {
        if !self.connected {
            return;
        }
        let at = start + ms(now);
        if speaks && now.is_multiple_of(BLOCK) {
            self.spoken += 1;
            let track = Track::Voice(self.call().sent);
            if let Some(p) = self
                .call()
                .audio_packet(track, Box::new([1; SAMPLES]), at, true)
            {
                self.call().sent += 1;
                self.send(now, p);
            }
        }
        if now.is_multiple_of(5) {
            let c = self.call();
            if at >= c.refresh {
                c.refresh = at + REFRESH;
                let pulse = c.timing.pulse(at);
                self.send(now, pulse);
            }
        }
    }
    fn oldest(&self) -> u64 {
        self.heard.iter().map(|h| h.1).max().unwrap_or(0)
    }
    /// Time from `end` until audio is heard again.
    fn back(&self, end: u64) -> Option<u64> {
        self.heard.iter().find(|h| h.0 >= end).map(|h| h.0 - end)
    }
    fn heard_in(&self, time: Range<u64>) -> usize {
        self.heard.iter().filter(|h| time.contains(&h.0)).count()
    }
}

/// The first end calls, the second answers.
fn call(routes: [Route; 2], length: u64, speaks: impl Fn(usize, u64) -> bool) -> [End; 2] {
    let start = Instant::now();
    let end = |role, wire, id, route| End {
        calls: role,
        id,
        wire,
        path: Path::new(route),
        connected: false,
        spoken: 0,
        pulses: vec![],
        heard: vec![],
    };
    let (mut one, mut two) = (Calls::new(Role::Client), Calls::new(Role::Server));
    let (wire, x) = one.begin(start).unwrap();
    let Ok((CallEvent::Incoming(y), None)) = two.receive(wire, Packet::Ring, start) else {
        panic!()
    };
    two.active(y).unwrap().answer(start);
    let [first, second] = routes;
    let mut ends = [end(one, wire, x, first), end(two, wire, y, second)];
    ends[1].send(0, Packet::Answer);
    for now in 0..length {
        for i in [0, 1] {
            ends[i].work(start, now, speaks(i, now));
            ends[i].path.step(now);
            while ends[i].path.flying.front().is_some_and(|p| p.0 <= now) {
                let (_, spoken, packet) = ends[i].path.flying.pop_front().unwrap();
                ends[1 - i].accept(start, now, spoken, packet);
            }
        }
    }
    ends
}
fn always(_: usize, _: u64) -> bool {
    true
}

#[test]
fn steady_delays_preserve_the_first_audio_blocks() {
    for delay in [0, 40, 130, 300, 600] {
        let ends = call([Route::steady(delay), Route::steady(delay)], 12_000, always);
        for i in [0, 1] {
            let travelling = (delay / BLOCK) as usize + 1;
            assert!(
                ends[i].heard.len() + travelling >= ends[1 - i].spoken,
                "{delay}"
            );
            assert_eq!(ends[i].oldest(), delay);
            // One pulse each 250 ms and no pause.
            assert!(ends[i].pulses.len() <= 12_000 / 250 + 1);
        }
    }
}

#[test]
fn speech_resumes_after_the_queue_drains() {
    const FAST: u64 = 1_000_000;
    for (length, relay, rate) in [
        (300, 40, FAST),
        (700, 40, FAST),
        (3450, 0, FAST),
        (3450, 40, FAST),
        (3450, 200, FAST),
        (3450, 400, FAST),
        (3450, 40, 64_000),
        (3450, 40, 46_000),
        (3450, 40, 40_000),
    ] {
        for one_way in [false, true] {
            let slow = Route::relay(3000..3000 + length, relay, rate);
            // With one-way loss the sender can still receive pulses, so
            // outgoing progress limits the backlog. With two-way loss
            // budget for a further pause after the relay becomes usable.
            let (other, queue, rounds) = if one_way {
                (Route::steady(5), 4 * REFRESH, 3)
            } else {
                (slow.clone(), 5 * REFRESH, 2)
            };
            let queue = queue.as_millis() as u64;
            // Allow for draining the queue and recalibrating the delay.
            let drained = queue / BLOCK * 790_000 / rate + rounds * 2 * relay;
            let limit = drained + 2 * 2 * relay + 300;
            let ends = call([slow, other], 20_000, always);
            for i in if one_way { 1..2 } else { 0..2 } {
                let case = format!("{length} {relay} {rate} {one_way} {i}");
                let back = ends[i].back(3000 + length).expect(&case);
                assert!(back <= limit, "{case}: {back}");
                assert!(ends[i].oldest() <= relay + EXTRA + BLOCK, "{case}");
                assert!(ends[i].heard_in(10_000..20_000) >= 450, "{case}");
            }
        }
    }
}

#[test]
fn a_second_outage_during_recovery_plays_no_old_sound() {
    // Together both outages stay below the silence that ends a call.
    for (relay, rate) in [(40, 1_000_000), (200, 1_000_000), (40, 46_000)] {
        for wait in (10..2500).step_by(30) {
            let mut route = Route::relay(3000..6450, relay, rate);
            route.second = 6450 + wait..6450 + wait + 2000;
            for one_way in [false, true] {
                let other = if one_way {
                    Route::steady(5)
                } else {
                    route.clone()
                };
                let ends = call([route.clone(), other], 18_000, always);
                for end in if one_way { &ends[1..] } else { &ends[..] } {
                    let case = format!("{relay} {rate} {wait} {one_way}");
                    assert!(
                        end.oldest() <= relay + EXTRA + 2 * BLOCK,
                        "{case}: {}",
                        end.oldest()
                    );
                    assert!(end.heard_in(16_000..18_000) >= 90, "{case}");
                }
            }
        }
    }
}

#[test]
fn a_relay_below_the_rate_of_speech_stays_current_with_gaps() {
    let slow = || Route::relay(3000..6450, 40, 30_000);
    let ends = call([slow(), slow()], 30_000, always);
    for end in &ends {
        assert!(end.oldest() <= 40 + EXTRA + 2 * BLOCK);
        assert!(end.heard_in(10_000..30_000) >= 200);
        let times = end.heard.iter().map(|h| h.0).filter(|at| *at > 10_000);
        let gap = times.clone().zip(times.skip(1)).map(|(a, b)| b - a).max();
        assert!(gap.unwrap() <= 2500);
    }
}

#[test]
fn a_first_word_spoken_in_an_outage_cannot_set_the_baseline() {
    // Start sending from the answering endpoint during the outage.
    let route = || Route::relay(4000..7450, 40, 1_000_000);
    for from in [4000, 5000, 7400] {
        let ends = call([route(), route()], 14_000, |i, now| i == 0 || now >= from);
        assert!(ends[0].oldest() <= 40 + EXTRA, "{from}");
        assert!(ends[0].back(7450).unwrap() <= 700, "{from}");
    }
    // Delay the caller's Start packet and first pulse together.
    let late = || Route::relay(1..3000, 40, 1_000_000);
    let ends = call([late(), late()], 9000, always);
    for end in ends {
        assert!(end.oldest() <= 40 + EXTRA + BLOCK, "{}", end.oldest());
        assert!(end.heard_in(5000..9000) >= 190);
    }
}

#[test]
fn short_words_survive_quiet_a_slower_route_and_a_second_outage() {
    let ptt = |_: usize, now: u64| now % 3000 < 300;
    let ends = call([Route::steady(40), Route::steady(40)], 30_000, ptt);
    for i in [0, 1] {
        assert_eq!(ends[i].heard.len(), ends[1 - i].spoken);
    }
    // Pulses must recalibrate across a 500 ms increase during silence.
    let slower = || Route::relay(4000..4400, 505, 1_000_000);
    let ends = call([slower(), slower()], 30_000, ptt);
    for end in &ends {
        assert_eq!(end.heard_in(9000..30_000), 7 * 15);
        assert!(end.oldest() <= 505 + EXTRA);
    }
}

#[test]
fn silence_needs_four_pulses_each_second() {
    let ends = call([Route::steady(40), Route::steady(40)], 20_000, |_, _| false);
    for end in &ends {
        assert!(
            (78..=81).contains(&end.pulses.len()),
            "{}",
            end.pulses.len()
        );
    }
}

fn at(start: Instant, now: u64) -> Instant {
    start + ms(now)
}
fn hear(clock: &mut Timing, pulse: Packet, now: Instant) -> io::Result<bool> {
    let Packet::TimedPulse {
        elapsed_ms,
        heard_ms,
        pause,
        paused,
    } = pulse
    else {
        panic!()
    };
    clock.feedback(elapsed_ms, heard_ms, pause, paused, now)
}
fn flags(pulse: &Packet) -> (bool, bool) {
    match pulse {
        Packet::TimedPulse { pause, paused, .. } => (*pause, *paused),
        _ => panic!(),
    }
}
/// Two endpoints calibrated on a zero-delay path.
fn pair(start: Instant) -> [Timing; 2] {
    let mut both = [Timing::new(start), Timing::new(start)];
    for i in [0, 1] {
        let first = both[i].pulse(start);
        assert!(!hear(&mut both[1 - i], first, start).unwrap());
        assert!(both[1 - i].baseline_ms.is_some());
    }
    both
}

#[test]
fn audio_is_late_until_a_current_pulse_has_arrived() {
    let start = Instant::now();
    let pulse = |heard_ms| Packet::TimedPulse {
        elapsed_ms: 0,
        heard_ms,
        pause: false,
        paused: false,
    };
    for (trip, current) in [(600, true), (ROUND_MS, true), (ROUND_MS + 1, false)] {
        let mut clock = Timing::new(start);
        assert_eq!(
            hear(&mut clock, pulse(0), at(start, trip)).unwrap(),
            !current
        );
        assert_eq!(clock.late(20, at(start, trip + 20)).unwrap(), !current);
        assert_eq!(flags(&clock.pulse(at(start, trip + 20))).0, !current);
    }
    let mut clock = Timing::new(start);
    assert!(clock.late(20, at(start, 20)).unwrap());
}

#[test]
fn muted_hours_with_drifting_clocks_do_not_cost_the_first_word() {
    let start = Instant::now();
    let [mut speaker, mut listener] = pair(start);
    // The clock of the speaker loses 0.02 %.
    let slow = |now: u64| at(start, now - now / 5000);
    for now in (250..=7_200_000).step_by(250) {
        let pulse = speaker.pulse(slow(now));
        assert!(!hear(&mut listener, pulse, at(start, now + 40)).unwrap());
    }
    let first = speaker.stamp(slow(7_200_100));
    assert!(!listener.late(first, at(start, 7_200_140)).unwrap());
}

/// The listener asks for a pause, and both ends agree on the new transit time.
/// `late` is the time on the listener's clock minus that on the speaker's.
fn agree(speaker: &mut Timing, listener: &mut Timing, start: Instant, now: u64, late: u64) {
    let ask = listener.pulse(at(start, now + late));
    assert_eq!(flags(&ask), (true, false));
    assert!(hear(speaker, ask, at(start, now)).unwrap());
    assert!(speaker.paused(at(start, now)));
    let empty = speaker.pulse(at(start, now));
    assert_eq!(flags(&empty), (false, true));
    assert!(hear(listener, empty, at(start, now + late)).unwrap());
    let release = listener.pulse(at(start, now + late));
    assert_eq!(flags(&release), (false, false));
    let now = now + 60;
    assert!(hear(speaker, release, at(start, now)).unwrap());
    assert!(!speaker.paused(at(start, now)));
    let first = speaker.pulse(at(start, now));
    assert!(!hear(listener, first, at(start, now + late)).unwrap());
    let block = speaker.stamp(at(start, now + 20));
    assert!(!listener.late(block, at(start, now + late + 20)).unwrap());
}

#[test]
fn a_clock_that_stops_in_sleep_does_not_end_the_call() {
    let start = Instant::now();
    // The clock of the listener stops. Later packets seem to come early.
    let [mut speaker, mut listener] = pair(start);
    for (now, missing) in [(5000, 4000), (12_000, 8000), (40_000, 30_000)] {
        let block = speaker.stamp(at(start, now));
        assert!(!listener.late(block, at(start, now - missing)).unwrap());
    }
    // The clock of the speaker stops. Later packets seem to come late.
    let [mut speaker, mut listener] = pair(start);
    let block = speaker.stamp(at(start, 1000));
    assert!(listener.late(block, at(start, 5000)).unwrap());
    agree(&mut speaker, &mut listener, start, 1250, 4000);
}

#[test]
fn a_delayed_release_requires_another_pause() {
    let start = Instant::now();
    let [mut speaker, mut listener] = pair(start);
    let block = speaker.stamp(at(start, 1000));
    assert!(listener.late(block, at(start, 1500)).unwrap());
    let ask = listener.pulse(at(start, 1750));
    assert!(hear(&mut speaker, ask, at(start, 1755)).unwrap());
    let empty = speaker.pulse(at(start, 1755));
    assert!(hear(&mut listener, empty, at(start, 1760)).unwrap());
    let release = listener.pulse(at(start, 1760));
    assert!(hear(&mut speaker, release, at(start, 1900)).unwrap());
    // The path stalls. The answer and the audio behind it are old.
    let first = speaker.pulse(at(start, 1900));
    let block = speaker.stamp(at(start, 1920));
    let now = 1760 + ROUND_MS + 1;
    assert!(hear(&mut listener, first, at(start, now)).unwrap());
    assert!(listener.late(block, at(start, now)).unwrap());
    agree(&mut speaker, &mut listener, start, now + 100, 5);
}

#[test]
fn a_pulse_from_the_old_queue_cannot_set_the_baseline() {
    let start = Instant::now();
    let [mut speaker, mut listener] = pair(start);
    let block = speaker.stamp(at(start, 1000));
    assert!(listener.late(block, at(start, 1500)).unwrap());
    let ask = listener.pulse(at(start, 1750));
    assert!(hear(&mut speaker, ask, at(start, 1755)).unwrap());
    // Both pulses wait behind the audio that was sent before the pause.
    let queued = [1755, 2005].map(|now| speaker.pulse(at(start, now)));
    for (pulse, answer) in queued.into_iter().zip([true, false]) {
        assert_eq!(hear(&mut listener, pulse, at(start, 2700)).unwrap(), answer);
        assert_eq!(listener.baseline_ms, None);
    }
    let release = listener.pulse(at(start, 2700));
    assert!(hear(&mut speaker, release, at(start, 2705)).unwrap());
    let first = speaker.pulse(at(start, 2705));
    assert!(!hear(&mut listener, first, at(start, 2710)).unwrap());
    assert_eq!(listener.baseline_ms, Some(5));
}

#[test]
fn pulses_are_checked_and_answers_are_limited() {
    let start = Instant::now();
    let pulse = |elapsed_ms, heard_ms, pause| Packet::TimedPulse {
        elapsed_ms,
        heard_ms,
        pause,
        paused: pause,
    };
    // The peer cannot confirm a timestamp beyond the last one sent.
    let [mut a, _] = pair(start);
    a.stamp(at(start, 100));
    assert!(hear(&mut a, pulse(0, 101, false), at(start, 200)).is_err());
    let [mut a, _] = pair(start);
    a.stamp(at(start, 100));
    assert!(hear(&mut a, pulse(0, 100, false), at(start, 200)).is_ok());
    assert!(hear(&mut a, pulse(0, 99, false), at(start, 200)).is_err());
    // Time cannot go back, in pulses or in audio.
    let [mut a, _] = pair(start);
    assert!(hear(&mut a, pulse(50, 0, false), start).is_ok());
    assert!(!a.late(50, start).unwrap());
    assert!(a.late(49, start).is_err());
    assert!(hear(&mut a, pulse(49, 0, false), start).is_err());
    // Even the largest timestamp must fit in the offset calculation.
    assert!(hear(&mut a, pulse(u64::MAX, 0, true), start).is_ok());
    assert!(
        a.late(u64::MAX, start + Duration::from_secs(u32::MAX.into()))
            .is_ok()
    );

    let [mut a, _] = pair(start);
    let answers = (0..1000).filter(|now| {
        let last = a.stamp(at(start, *now));
        hear(&mut a, pulse(*now, last, now % 2 == 0), at(start, *now)).unwrap()
    });
    assert!(answers.count() as u128 <= 1000 / ANSWER_INTERVAL.as_millis());
}

#[test]
fn one_way_loss_stops_audio_until_the_peer_reports_progress() {
    let start = Instant::now();
    let mut clock = Timing::new(start);
    let pulse = |n: u64, heard_ms| Packet::TimedPulse {
        elapsed_ms: 250 * n,
        heard_ms,
        pause: false,
        paused: false,
    };
    for n in 1..=4 {
        let now = at(start, 250 * n);
        clock.pulse(now);
        hear(&mut clock, pulse(n, 250), now).unwrap();
        assert_eq!(clock.paused(now), n == 4);
    }
    hear(&mut clock, pulse(5, 1000), at(start, 1250)).unwrap();
    assert!(!clock.paused(at(start, 1250)));
}

#[test]
fn a_slow_queue_cannot_set_the_new_baseline() {
    let start = Instant::now();
    let [mut speaker, mut listener] = pair(start);
    for i in 1..=500 {
        assert!(listener.late(i * 20, at(start, 3450 + i * 17)).unwrap());
    }
    speaker.stamp(at(start, 10_000));
    agree(&mut speaker, &mut listener, start, 12_000, 40);
}
