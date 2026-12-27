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
struct Attempts(VecDeque<(PeerId, Instant)>);

impl Attempts {
    // A canceled check still consumes an allowance. Two listeners for
    // the same friend cannot both reserve a probe in the same interval.
    fn admit(&mut self, peer: PeerId, now: Instant) -> Admission {
        while self
            .0
            .front()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= WINDOW)
        {
            self.0.pop_front();
        }
        let mut recent = self.0.iter().rev().filter(|(id, _)| *id == peer);
        if self.0.len() >= PER_PROFILE
            || recent
                .next()
                .is_some_and(|(_, at)| now.saturating_duration_since(*at) < COOLDOWN)
            || recent.count() >= PER_FRIEND - 1
        {
            return Admission::Deny;
        }
        if let Some((_, at)) = self.0.iter().rev().nth(BURST - 1)
            && now.saturating_duration_since(*at) < Duration::from_secs(1)
        {
            return Admission::Retry(*at + Duration::from_secs(1));
        }
        self.0.push_back((peer, now));
        Admission::Allow
    }
}

#[derive(PartialEq, Debug)]
enum Admission {
    Allow,
    Retry(Instant),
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

impl Policy {
    pub(super) fn new(links: Links) -> Self {
        Self {
            links,
            attempts: Arc::default(),
        }
    }

    // Only the blocking setup worker waits for a slot. The original
    // stream stays authenticated and available if the burst continues.
    fn reserve(&self, peer: PeerId, lease: &Lease, limit: Instant) -> bool {
        let until = limit.min(Instant::now() + Duration::from_secs(2));
        while lease.active() && Instant::now() < until {
            let admission = self
                .attempts
                .lock()
                .map(|mut a| a.admit(peer, Instant::now()))
                .unwrap_or(Admission::Deny);
            match admission {
                Admission::Allow => return true,
                Admission::Retry(at) if at < until => std::thread::sleep(
                    at.saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(50)),
                ),
                _ => return false,
            }
        }
        false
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
        let local = self
            .reserve(peer, lease, limit)
            .then(|| {
                connector
                    .observe(
                        control.operator(),
                        limit.min(Instant::now() + OBSERVE),
                        directory::is_public,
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
