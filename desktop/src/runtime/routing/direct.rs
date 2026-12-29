//! Direct route admission for one open profile.

use super::{Links, Tunnel, directory, record::Lease};
use damson_core::PeerId;
use damson_transport::{RelayStream, Rendezvous};
use std::collections::VecDeque;
use std::io;
use std::net::SocketAddrV4;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);
const COOLDOWN: Duration = Duration::from_secs(2);
const PER_FRIEND: usize = 3;
const PER_PROFILE: usize = 2 * crate::runtime::profile::MAX_FRIENDS;
pub(super) const BURST: usize = 8;
const OBSERVE: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Attempts {
    starts: VecDeque<(PeerId, Instant)>,
    waiting: VecDeque<PeerId>,
}

impl Attempts {
    // A canceled check still consumes an allowance. Two listeners for
    // the same friend cannot both reserve a probe in the same interval.
    fn admit(&mut self, peer: PeerId, now: Instant) -> Admission {
        while self
            .starts
            .front()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= WINDOW)
        {
            self.starts.pop_front();
        }
        let mut recent = self.starts.iter().rev().filter(|(id, _)| *id == peer);
        if self.starts.len() >= PER_PROFILE
            || recent
                .next()
                .is_some_and(|(_, at)| now.saturating_duration_since(*at) < COOLDOWN)
            || recent.count() >= PER_FRIEND - 1
        {
            return Admission::Deny;
        }
        let mut free = BURST;
        let mut next = None;
        for &(_, at) in self.starts.iter().rev() {
            if now.saturating_duration_since(at) >= Duration::from_secs(1) {
                break;
            }
            let expires = at + Duration::from_secs(1);
            free -= 1;
            if free == 0 {
                return Admission::Retry(expires);
            }
            next = Some(expires);
        }
        // Each earlier waiter has first claim on one opening. Charge only
        // actual starts, since delayed workers may wake in the same interval.
        let ahead = self.waiting.iter().take_while(|&&id| id != peer).count();
        if ahead >= free {
            // Earlier waiters own the current openings. Another start
            // may expire before the next cancellation check.
            return Admission::Wait(next);
        }
        self.starts.push_back((peer, now));
        Admission::Allow
    }
}

#[derive(PartialEq, Debug)]
enum Admission {
    Allow,
    Retry(Instant),
    Wait(Option<Instant>),
    Deny,
}

#[derive(Clone)]
pub(in crate::runtime) struct Policy {
    links: Links,
    attempts: Arc<Mutex<Attempts>>,
}

fn allowed(addr: SocketAddrV4, seeds: &[SocketAddrV4]) -> bool {
    addr.port() >= 1024
        && directory::is_public(*addr.ip())
        && !seeds.iter().any(|seed| seed.ip() == addr.ip())
}

// The setup worker holds the authenticated relay until both peers
// finish negotiation. Messages can flow only after it returns.
fn reserve(queue: &Mutex<Attempts>, peer: PeerId, lease: &Lease, limit: Instant) -> bool {
    let until = limit.min(Instant::now() + Duration::from_secs(2));
    let Ok(mut attempts) = queue.lock() else {
        return false;
    };
    if attempts.waiting.contains(&peer) {
        return false;
    }
    attempts.waiting.push_back(peer);
    let admitted = loop {
        if !lease.active() {
            break false;
        }
        let now = Instant::now();
        if now >= until {
            break false;
        }
        let wake = match attempts.admit(peer, now) {
            Admission::Allow => break true,
            Admission::Retry(at) if at < until => at,
            Admission::Wait(next) => next.unwrap_or(until).min(until),
            _ => break false,
        };
        drop(attempts);
        std::thread::sleep(
            wake.saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50)),
        );
        let Ok(next) = queue.lock() else {
            return false;
        };
        attempts = next;
    };
    attempts.waiting.retain(|&id| id != peer);
    admitted
}

impl Policy {
    pub(super) fn new(links: Links) -> Self {
        Self {
            links,
            attempts: Arc::default(),
        }
    }

    pub(super) fn expand(&mut self, links: Links) {
        self.links = links;
    }

    pub(in crate::runtime) fn prepare(
        &self,
        peer: PeerId,
        approved: bool,
        lease: &Lease,
        control: &mut Rendezvous<'_>,
    ) -> io::Result<Option<Tunnel>> {
        let limit = control.attempt_deadline();
        if !control.agree(approved && Instant::now() < limit && lease.active())? {
            return Ok(None);
        }
        let connector = &self.links.saved;
        let local = reserve(&self.attempts, peer, lease, limit)
            .then(|| {
                connector
                    .observe(
                        control.operator(),
                        limit.min(Instant::now() + OBSERVE),
                        directory::is_public,
                        || lease.active(),
                    )
                    .ok()
            })
            .flatten()
            .filter(|c| allowed(c.observed(), &self.links.seeds))
            .filter(|c| lease.attach(Box::new(c.interrupt())));
        let observed = local.as_ref().map(|c| c.observed());
        let next = connector.prepare_path(
            control,
            local,
            |addr| {
                lease.active()
                    && allowed(addr, &self.links.seeds)
                    && observed.is_some_and(|here| here.ip() != addr.ip())
            },
            limit,
        )?;
        Ok(next.filter(|stream| lease.attach(stream.interrupt())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn later_arrivals_leave_the_next_opening_for_a_waiting_friend() {
        let mut attempts = Attempts::default();
        let start = Instant::now();
        for index in 0..BURST {
            let at = start + Duration::from_millis(index as u64);
            assert_eq!(attempts.admit(PeerId(index as u128), at), Admission::Allow);
        }
        let first = PeerId(10);
        let second = PeerId(11);
        let next = start + Duration::from_secs(1);
        attempts.waiting.extend([first, second]);
        assert_eq!(
            attempts.admit(first, start + Duration::from_millis(100)),
            Admission::Retry(next)
        );
        let later = next + Duration::from_millis(1);
        assert_eq!(attempts.admit(second, next), Admission::Wait(Some(later)));
        assert_eq!(attempts.admit(first, next), Admission::Allow);
        attempts.waiting.pop_front();
        assert_eq!(
            attempts.admit(PeerId(12), later),
            Admission::Wait(Some(later + Duration::from_millis(1)))
        );
        assert_eq!(attempts.admit(second, later), Admission::Allow);
    }

    #[test]
    fn queued_checks_can_start_before_an_earlier_worker_wakes() {
        let start = Instant::now();
        let mut attempts = Attempts::default();
        for id in 0..BURST {
            let at = start + Duration::from_millis(id as u64);
            assert_eq!(attempts.admit(PeerId(id as u128), at), Admission::Allow);
        }
        let first = PeerId(10);
        let second = PeerId(11);
        attempts.waiting.extend([first, second]);
        let now = start + Duration::from_secs(1);
        let next = now + Duration::from_millis(1);
        assert_eq!(attempts.admit(second, now), Admission::Wait(Some(next)));
        assert_eq!(attempts.admit(second, next), Admission::Allow);
        attempts.waiting.pop_back();
        assert_eq!(attempts.admit(first, next), Admission::Allow);
        assert_eq!(
            attempts.admit(PeerId(12), next),
            Admission::Retry(next + Duration::from_millis(1))
        );
    }

    #[test]
    fn cancellation_and_duplicate_workers_do_not_remove_another_waiter() {
        let queue = Mutex::new(Attempts::default());
        let waiting = PeerId(1);
        queue.lock().unwrap().waiting.push_back(waiting);
        let limit = Instant::now() + Duration::from_secs(2);
        let canceled = Lease::default();
        canceled.retire();
        assert!(!reserve(&queue, PeerId(2), &canceled, limit));
        let active = Lease::default();
        assert!(!reserve(&queue, waiting, &active, limit));
        assert!(!reserve(&queue, PeerId(2), &active, Instant::now()));
        assert!(reserve(&queue, PeerId(2), &active, limit));
        let attempts = queue.lock().unwrap();
        assert_eq!(attempts.waiting, [waiting]);
        assert_eq!(attempts.starts.len(), 1);
    }

    #[test]
    fn canceling_a_waiter_gives_the_next_friend_the_first_opening() {
        let queue = Mutex::new(Attempts::default());
        let start = Instant::now();
        for id in 0..BURST {
            queue
                .lock()
                .unwrap()
                .starts
                .push_back((PeerId(id as u128), start));
        }
        let limit = start + Duration::from_secs(2);
        let wait_for = |expected: &[PeerId]| {
            while !queue.lock().unwrap().waiting.iter().eq(expected) {
                assert!(Instant::now() < limit);
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let first = Lease::default();
        let second = Lease::default();
        let third = Lease::default();
        let [a, b, c] = [PeerId(10), PeerId(11), PeerId(12)];
        std::thread::scope(|scope| {
            let one = scope.spawn(|| reserve(&queue, a, &first, limit));
            wait_for(&[a]);
            let two = scope.spawn(|| reserve(&queue, b, &second, limit));
            wait_for(&[a, b]);
            let three = scope.spawn(|| reserve(&queue, c, &third, limit));
            wait_for(&[a, b, c]);

            first.retire();
            assert!(!one.join().unwrap());
            wait_for(&[b, c]);

            // Release one opening at a time while the other starts remain recent.
            queue.lock().unwrap().starts.pop_front();
            assert!(two.join().unwrap());
            wait_for(&[c]);
            queue.lock().unwrap().starts.pop_front();
            assert!(three.join().unwrap());
        });
        let attempts = queue.lock().unwrap();
        assert!(attempts.waiting.is_empty());
        assert_eq!(attempts.starts.len(), BURST);
    }

    #[test]
    fn simultaneous_attempts_and_restarts_share_a_bounded_allowance() {
        use Admission::*;
        let now = Instant::now();
        let mut a = Attempts::default();
        for i in 0..8 {
            assert_eq!(a.admit(PeerId(i), now), Allow);
        }
        assert_eq!(
            a.admit(PeerId(8), now + Duration::from_millis(999)),
            Retry(now + Duration::from_secs(1))
        );
        assert_eq!(a.admit(PeerId(8), now + Duration::from_secs(1)), Allow);
        assert_eq!(a.admit(PeerId(0), now + Duration::from_secs(1)), Deny);
        assert_eq!(a.admit(PeerId(0), now + COOLDOWN), Allow);
        assert_eq!(a.admit(PeerId(0), now + 2 * COOLDOWN), Allow);
        assert_eq!(a.admit(PeerId(0), now + 3 * COOLDOWN), Deny);
        assert_eq!(a.admit(PeerId(0), now + WINDOW), Allow);
        let mut all = Attempts::default();
        for i in 0..PER_PROFILE {
            assert_eq!(
                all.admit(
                    PeerId(i as u128),
                    now + Duration::from_secs((i / BURST) as u64)
                ),
                Allow
            );
        }
        assert_eq!(all.admit(PeerId(0), now + Duration::from_secs(59)), Deny);
        assert_eq!(all.admit(PeerId(0), now + WINDOW), Allow);
    }

    #[test]
    fn reserved_addresses_and_bootstrap_hosts_are_never_candidates() {
        let host = |ip, port| SocketAddrV4::new(Ipv4Addr::from(ip), port);
        let seed = host([1, 1, 1, 1], 49001);
        for ip in [
            [0, 0, 0, 0],
            [10, 1, 1, 1],
            [127, 0, 0, 1],
            [192, 0, 2, 2],
            [169, 254, 1, 3],
            [100, 64, 0, 2],
            [198, 18, 0, 1],
            [224, 0, 0, 1],
            [255, 255, 255, 255],
            [1, 1, 1, 1],
        ] {
            assert!(!allowed(host(ip, 62000), &[seed]));
        }
        assert!(!allowed(host([1, 1, 1, 2], 1023), &[seed]));
        assert!(allowed(host([1, 1, 1, 2], 1024), &[seed]));
    }
}
