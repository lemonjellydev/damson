//! Relay introductions and authenticated reconnection to saved contacts.
//! Invitations contain operator numbers. Only a trusted build supplies URLs.

pub(super) mod direct;
pub(super) mod directory;

use crate::runtime::profile::Opened;
pub(crate) use damson_relay::Tunnel;
use damson_relay::{Connector, Listener, RelayUrl};
use damson_transport::{
    RelayStream, Session,
    pairing::{RelayCode, RelayRoute},
};
use std::{
    io,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    task::JoinSet,
    time::{sleep, timeout},
};
pub(crate) type Res<T> = Result<T, &'static str>;

/// Only an approved build can supply the relay and bootstrap table. A
/// missing table selects the local protocol. A malformed table fails startup.
pub(crate) struct Deployment {
    pub relays: [&'static str; 4],
    pub seeds: &'static [SocketAddrV4],
}

pub(crate) const DEPLOYMENT: Option<Deployment> = None;

impl Deployment {
    /// Isolated tests with local bootstrap nodes use `Links::new` instead.
    pub fn open(self) -> io::Result<Links> {
        if !self.seeds.iter().all(|s| directory::is_public(*s.ip())) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let parse = |s: &str| {
            let url: RelayUrl = s.parse().map_err(|_| io::ErrorKind::InvalidInput)?;
            if url.scheme() != "https" {
                return Err(io::Error::from(io::ErrorKind::InvalidInput));
            }
            Ok(url)
        };
        let [a, b, c, d] = self.relays;
        Links::new(
            [parse(a)?, parse(b)?, parse(c)?, parse(d)?],
            self.seeds.to_vec(),
        )
    }
}

/// A process uses a trusted routing table for its lifetime. Only the operator
/// numbers and temporary endpoint identities can come from an invitation.
#[derive(Clone)]
pub(crate) struct Links {
    pub(super) introductions: Arc<Connector>,
    pub(super) saved: Arc<Connector>,
    seeds: Arc<[SocketAddrV4]>,
}

// A live friend holds one endpoint. The last friend may need to reserve
// all four operators before its first pair of listeners can start.
const SAVED_ENDPOINTS: u16 = super::profile::MAX_FRIENDS as u16 + IDS.len() as u16;

impl Links {
    pub(crate) fn new(relays: [RelayUrl; 4], seeds: Vec<SocketAddrV4>) -> io::Result<Self> {
        directory::validate_seeds(&seeds).map_err(|_| io::ErrorKind::InvalidInput)?;
        let endpoints = std::array::from_fn::<_, 4, _>(|i| (IDS[i], relays[i].clone()));
        let handle = tokio::runtime::Handle::current();
        Ok(Self {
            introductions: Arc::new(Connector::new(handle.clone(), 16, endpoints.clone())?),
            saved: Arc::new(Connector::with_path_slots(
                handle,
                SAVED_ENDPOINTS,
                direct::BURST as u16,
                endpoints,
            )?),
            seeds: seeds.into(),
        })
    }

    pub(crate) async fn close(&self) -> io::Result<()> {
        let end = Instant::now() + Duration::from_secs(11);
        let (a, b) = tokio::join!(self.introductions.close(end), self.saved.close(end));
        a.and(b)
    }
}

pub(super) struct Routes {
    pub(super) links: Links,
    pub(super) direct: direct::Policy,
    pub(super) pool: record::Pool,
    pub(super) listeners: Arc<schedule::ListenerQueue>,
    pub(super) creating: Option<super::network::Job<Offers>>,
}
impl Routes {
    pub(super) fn new(links: Links) -> Self {
        Self {
            direct: direct::Policy::new(links.clone()),
            links,
            pool: Default::default(),
            listeners: Default::default(),
            creating: None,
        }
    }
}

pub(crate) async fn probe(connector: Arc<Connector>, code: RelayCode) -> Res<(Tunnel, RelayCode)> {
    let t = connector
        .probe_invitation(&code, Instant::now() + Duration::from_secs(14))
        .await
        .map_err(|_| "no-route")?;
    Ok((t, code))
}
// These numbers are part of the invitation and saved route formats.
// Never reassign a number to another operator.
pub(super) const IDS: [u8; 4] = [1, 2, 3, 4];
fn abort() -> io::Error {
    io::ErrorKind::ConnectionAborted.into()
}
fn expired() -> io::Error {
    io::ErrorKind::TimedOut.into()
}
pub(crate) fn step<T, E>(r: Result<T, E>, label: &'static str) -> Res<T> {
    r.map_err(|_| label)
}
pub(crate) struct Credentials {
    pub(crate) proofs: Arc<tokio::sync::Semaphore>,
    pub(super) direct: direct::Policy,
    pub(crate) lease: record::Lease,
    pub(crate) identity: damson_transport::Identity,
    pub(super) friend: crate::runtime::profile::Friend,
}
pub(super) mod record;
pub(super) mod schedule;
use damson_transport::Role;
use std::net::SocketAddrV4;

type Pair = [RelayRoute; 2];
pub(crate) struct Offers {
    pub(crate) routes: Pair,
    endpoints: [Listener; 2],
}
pub(super) const LISTEN_WINDOW: Duration = Duration::from_secs(22);
pub(super) struct Renewal<'a> {
    pub connector: &'a Connector,
    pub listeners: &'a schedule::ListenerQueue,
    pub budget: &'a schedule::Budget,
    pub validity: record::Validity,
}

fn can_renew(
    listeners: &schedule::ListenerQueue,
    available: usize,
    reachable: [bool; 2],
    current: bool,
) -> bool {
    !listeners.waiting() && available >= IDS.len() && reachable == [true, true] && current
}

// Recheck capacity, both operators and the signed record at each boundary.
// Keep confirmed background offers for up to three windows. A manual retry
// ends the extension without discarding proofs already in progress.
async fn admission_window(status: &[damson_relay::ListenerStatus; 2], extend: Option<Renewal<'_>>) {
    sleep(LISTEN_WINDOW).await;
    if let Some(Renewal {
        connector,
        listeners,
        budget,
        validity,
    }) = extend
    {
        for _ in 0..2 {
            if !can_renew(
                listeners,
                connector.available_slots(),
                status.each_ref().map(|s| s.reachable()),
                validity.covers(LISTEN_WINDOW),
            ) {
                return;
            }
            tokio::select! {
                _ = budget.explicit_request() => return,
                _ = sleep(LISTEN_WINDOW) => {}
            }
        }
    }
}

impl Offers {
    const REGISTRATION: Duration = Duration::from_secs(14);

    fn order() -> Res<[u8; 4]> {
        let mut order = IDS;
        let random = step(crate::runtime::vault::random::<3>(), "select")?;
        for (i, draw) in random.into_iter().enumerate() {
            order[i..].rotate_left(usize::from(draw) % (4 - i));
        }
        Ok(order)
    }

    pub(super) async fn for_reconnect(
        connector: &Connector,
        listeners: &schedule::ListenerQueue,
        budget: &schedule::Budget,
        check_period: impl FnOnce() -> Res<()>,
    ) -> Res<Self> {
        let order = Self::order()?;
        let registration = listeners
            .reserve(budget, || {
                connector.try_listen_pair(&order, Instant::now() + Self::REGISTRATION)
            })
            .await?;
        // A queued job may outlive its directory key. Check before the
        // first poll, while cancellation still releases every slot locally.
        check_period()?;
        let endpoints = registration.await.map_err(|_| "registration")?;
        Ok(Self::from_endpoints(endpoints))
    }

    pub(crate) async fn create(connector: Arc<Connector>) -> Res<Self> {
        let order = Self::order()?;
        let endpoints = connector
            .listen_pair(&order, Instant::now() + Self::REGISTRATION)
            .await
            .map_err(|_| "registration")?;
        Ok(Self::from_endpoints(endpoints))
    }

    fn from_endpoints(endpoints: [Listener; 2]) -> Self {
        let routes = endpoints.each_ref().map(Listener::route);
        Self { routes, endpoints }
    }
    pub(crate) fn status(&self) -> [damson_relay::ListenerStatus; 2] {
        self.endpoints.each_ref().map(Listener::status)
    }
    pub(crate) fn listen(self) -> (tokio::sync::mpsc::Receiver<Tunnel>, JoinSet<()>) {
        let (send, recv) = tokio::sync::mpsc::channel(2);
        let mut jobs = JoinSet::new();
        for mut ep in self.endpoints {
            let tx = send.clone();
            jobs.spawn(async move {
                while ep.is_active() {
                    let end = Instant::now() + damson_transport::pairing::LIFETIME;
                    if let Ok(stream) = ep.accept(end).await
                        && tx.send(stream).await.is_err()
                    {
                        break;
                    }
                    sleep(Duration::from_millis(100)).await;
                }
            });
        }
        (recv, jobs)
    }
    pub(super) async fn saved(
        self,
        p: &Credentials,
        extend: Option<Renewal<'_>>,
    ) -> Res<(Session, RelayRoute)> {
        let routes = self.routes;
        let status = self.status();
        let (mut incoming, mut listeners) = self.listen();
        let limit = admission_window(&status, extend);
        tokio::pin!(limit);
        let mut jobs = JoinSet::new();
        let mut slots: [Option<record::Lease>; record::MAX_PROOFS] = std::array::from_fn(|_| None);
        let mut admitting = true;
        let result = loop {
            if !admitting && jobs.is_empty() {
                break Err("listen-limit");
            }
            tokio::select! {
                biased;
                _=&mut limit, if admitting=>{
                    // Close admission, then finish the bounded proofs that
                    // were already in progress. Never discard a late READY.
                    admitting=false;
                    incoming.close();
                    listeners.shutdown().await;
                    while let Ok(queued)=incoming.try_recv(){drop(queued);}
                }
                Some(done)=jobs.join_next()=>{
                    let Ok((i,auth))=done else{break Err("worker")};
                    slots[i]=None;
                    if let Ok(s)=auth {break Ok((s,routes[i%routes.len()]));}
                }
                next=incoming.recv(), if admitting=>{
                    let Some(t)=next else {break Err("closed")};
                    let route=t.route();
                    let Some(i)=routes.iter().position(|v|*v==route) else{break Err("route")};
                    let Some(i)=(i..slots.len()).step_by(routes.len()).find(|&j|slots[j].is_none()) else{continue};
                    let attempt=record::Lease::default();
                    slots[i]=Some(attempt.clone());
                    let work=auth(p,t,Role::Server,None,attempt);
                    jobs.spawn_blocking(move || (i,work()));
                }
            }
        };
        listeners.shutdown().await;
        drop(incoming);
        for finish in slots.into_iter().flatten() {
            finish.retire();
        }
        while let Some(done) = jobs.join_next().await {
            let _ = done.map_err(|_| "join-auth")?;
        }
        result
    }
}
fn auth(
    p: &Credentials,
    stream: Tunnel,
    role: Role,
    validity: Option<record::Validity>,
    attempt: record::Lease,
) -> impl FnOnce() -> io::Result<Session> + Send + 'static {
    let f = &p.friend;
    let identity = p.identity.clone();
    let route = stream.route();
    let (peer, public, secret) = (f.peer, f.public.clone(), f.route.clone());
    let lease = p.lease.clone();
    let policy = p.direct.clone();
    let approved = f.bond == Some(crate::link::Bond::Friend);
    let global = p.proofs.clone();
    move || {
        let proof = global.try_acquire().map_err(|_| abort())?;
        let cancel = attempt.clone();
        let _permit = lease
            .enter(Box::new(move || cancel.retire()))
            .ok_or_else(abort)?;
        if !attempt.attach(stream.interrupt()) {
            return Err(abort());
        }
        let saved = damson_transport::SavedPeer {
            peer,
            public_key: &public,
            rendezvous: &secret,
        };
        // Queue time in the blocking pool is outside the reachability test.
        if let Some(window) = validity {
            window.check().map_err(|_| expired())?;
        }
        Session::reconnect_routed(
            stream,
            route,
            role,
            &identity,
            saved,
            Instant::now() + Duration::from_secs(16),
            |control| {
                // A slow mapping or blocked UDP must not occupy an
                // authentication permit needed by another friend.
                drop(proof);
                policy.prepare(peer, approved, &attempt, control)
            },
        )
    }
}
pub(crate) struct Candidate {
    link: Tunnel,
    validity: record::Validity,
    received: Instant,
}
impl Candidate {
    pub(crate) fn usable(&self) -> bool {
        self.received.elapsed() < Duration::from_secs(8) && self.validity.check().is_ok()
    }
}
pub(crate) async fn resume(p: &Credentials, candidate: Candidate) -> Res<(Session, RelayRoute)> {
    if !candidate.usable() {
        return Err("expired");
    }
    let Candidate {
        link: t, validity, ..
    } = candidate;
    validity.check()?;
    let route = t.route();
    let s = tokio::task::spawn_blocking(auth(
        p,
        t,
        Role::Client,
        Some(validity),
        record::Lease::default(),
    ))
    .await
    .map_err(|_| "worker")?
    .map_err(|_| "resume")?;
    Ok((s, route))
}
async fn first_reachable<T>(
    primary: impl Future<Output = Res<T>>,
    backup: impl Future<Output = Res<T>>,
    delay: Duration,
) -> Res<T> {
    tokio::pin!(primary, backup);
    if let Ok(result) = timeout(delay, &mut primary).await {
        return match result {
            Ok(t) => Ok(t),
            Err(_) => backup.await,
        };
    }
    tokio::select! {
        r=&mut primary => match r { Ok(t)=>Ok(t), Err(_)=>backup.await },
        r=&mut backup => match r { Ok(t)=>Ok(t), Err(_)=>primary.await }
    }
}
// Race only the reachability echo. Only the winner may begin a proof.
async fn dial(
    connect: impl Future<Output = io::Result<Tunnel>>,
    validity: record::Validity,
) -> Res<Tunnel> {
    validity.check()?;
    let t = connect.await.map_err(|_| "no-route")?;
    validity.check()?;
    Ok(t)
}

pub(crate) fn probe_saved(
    connector: &Connector,
    pair: Pair,
    validity: record::Validity,
) -> Res<Option<impl Future<Output = Res<Candidate>> + '_>> {
    if !connector.approves(pair) {
        return Err("route");
    }
    // Only a reserved endpoint spends a dial attempt. The record can
    // expire between the directory response and the reservation.
    let until = match validity.check() {
        Ok(until) => until,
        Err("expired") => return Ok(None),
        Err(reason) => return Err(reason),
    };
    let primary = match connector.try_connect(pair[0], until) {
        Ok(dial) => dial,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
        Err(_) => return Err("no-route"),
    };
    Ok(Some(async move {
        let echo = first_reachable(
            dial(primary, validity),
            dial(connector.connect(pair[1], until), validity),
            Duration::from_millis(1500),
        );
        let link = tokio::time::timeout_at(until.into(), echo)
            .await
            .map_err(|_| "expired")??;
        validity.check()?;
        Ok(Candidate {
            link,
            validity,
            received: Instant::now(),
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const PUBLIC: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(1, 0, 0, 1), 1);
    const LOCAL: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1);
    const SEEDS: &[SocketAddrV4] = &[PUBLIC];

    #[test]
    fn renewing_an_offer_requires_capacity_and_two_current_listeners() {
        let queue = schedule::ListenerQueue::default();
        assert!(can_renew(&queue, IDS.len(), [true, true], true));
        assert!(!can_renew(&queue, IDS.len() - 1, [true, true], true));
        assert!(!can_renew(&queue, IDS.len(), [true, true], false));
        for failed in [[false, true], [true, false], [false, false]] {
            assert!(!can_renew(&queue, IDS.len(), failed, true));
        }
    }

    #[test]
    fn an_available_pair_cannot_renew_ahead_of_a_waiting_listener() {
        use std::task::{Context, Waker};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let queue = schedule::ListenerQueue::default();
            let budget = schedule::ticket().0.budget();
            let mut waiting =
                Box::pin(queue.reserve(&budget, || Err::<(), _>(io::ErrorKind::WouldBlock.into())));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(waiting.as_mut().poll(&mut cx).is_pending());
            assert!(!can_renew(&queue, IDS.len(), [true, true], true));
            drop(waiting);
            assert!(can_renew(&queue, IDS.len(), [true, true], true));
        });
    }

    /// Creating the connectors sends nothing. Endpoints start on first use.
    #[test]
    fn a_deployment_needs_four_https_relays_and_a_bootstrap_address() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let relays = [
            "https://a.invalid/",
            "https://b.invalid/",
            "https://c.invalid/",
            "https://d.invalid/",
        ];
        assert!(
            Deployment {
                relays,
                seeds: SEEDS
            }
            .open()
            .is_ok()
        );
        assert!(Deployment { relays, seeds: &[] }.open().is_err());
        for wrong in ["http://127.0.0.1/", "https://a.invalid/", "a.invalid", ""] {
            let mut relays = relays;
            relays[3] = wrong;
            assert!(
                Deployment {
                    relays,
                    seeds: SEEDS
                }
                .open()
                .is_err()
            );
        }
        for seeds in [&[LOCAL][..], &[LOCAL, PUBLIC], &[PUBLIC, LOCAL]] {
            assert!(Deployment { relays, seeds }.open().is_err(), "{seeds:?}");
        }
        let relays = relays.map(|r| r.parse().unwrap());
        assert!(Links::new(relays, vec![LOCAL]).is_ok());
        // A malformed table would keep every profile of a release closed.
        if let Some(table) = DEPLOYMENT {
            assert!(table.open().is_ok());
        }
    }
}
