//! Ordered relay streams and authenticated direct paths for saved contacts.
//!
//! The application supplies trusted operators and chooses a route. The
//! invitation supplies only an operator number and a temporary endpoint.
//! Authenticate the contact separately with damson-transport.

mod backup;
pub mod direct;
mod endpoint;
mod names;
mod selection;
mod stream;
#[cfg(test)]
mod tests;

use damson_transport::pairing::RelayRoute;
use endpoint::Managed;
pub use iroh::RelayUrl;
use iroh::{EndpointId, endpoint::Incoming};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, ErrorKind};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
pub use stream::Tunnel;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::time::timeout_at;

// A relay URL must also fit in a saved contact's discovery record.
const MAX_URL_BYTES: usize = 249;
const SETUP: Duration = Duration::from_millis(6700);
const HANDSHAKE: Duration = Duration::from_secs(5);

/// Public IPv4 destinations allowed for relay DNS answers, discovery
/// bootstrap nodes and direct routes. This excludes deprecated 6to4.
pub fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    // The standard library has no stable predicates for these blocks.
    let reserved = matches!(
        ip.octets(),
        [0 | 240..=255, ..]
            | [100, 64..=127, ..]
            | [192, 0, 0, _]
            | [192, 88, 99, _]
            | [198, 18 | 19, ..]
    );
    !(reserved
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || ip.is_multicast())
}

fn valid_relay(url: &RelayUrl) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let local = host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback());
    (url.scheme() == "https" || (url.scheme() == "http" && local))
        && url.port() != Some(0)
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path() == "/"
        && url.as_str().len() <= MAX_URL_BYTES
}

fn denied() -> io::Error {
    ErrorKind::PermissionDenied.into()
}

fn expired() -> io::Error {
    ErrorKind::TimedOut.into()
}

fn stopped() -> io::Error {
    ErrorKind::ConnectionAborted.into()
}

fn reset() -> io::Error {
    ErrorKind::ConnectionReset.into()
}

async fn until<T>(end: Instant, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    if Instant::now() >= end {
        return Err(expired());
    }
    timeout_at(end.into(), work).await.map_err(|_| expired())?
}

struct Pool {
    runtime: Handle,
    admission: Mutex<()>,
    slots: Arc<Semaphore>,
    limit: u32,
    path_slots: u32,
    stopped: watch::Sender<bool>,
    close_failed: AtomicBool,
    names: iroh::dns::DnsResolver,
}

impl Pool {
    async fn pending<T>(&self, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        // Subscribe first so a close between the check and the first poll
        // also wakes work waiting for a relay or an incoming handshake.
        let mut stop = self.stopped.subscribe();
        self.check()?;
        tokio::select! {
            biased;
            _ = stop.changed() => Err(stopped()),
            result = work => result,
        }
    }

    fn check(&self) -> io::Result<()> {
        if *self.stopped.borrow() {
            return Err(stopped());
        }
        if Handle::try_current().map(|h| h.id()).ok() != Some(self.runtime.id()) {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(())
    }

    /// Take every slot an operation can need, or none. `WouldBlock` can
    /// clear when endpoints close. `InvalidInput` exceeds the pool's limit
    /// and cannot succeed later.
    fn reserve(&self, count: usize) -> io::Result<Reservation> {
        self.acquire(count, self.path_slots)
    }

    fn path_slot(&self) -> io::Result<OwnedSemaphorePermit> {
        self.acquire(1, 0)?.take()
    }

    // Poll under the same lock as ordinary reservations. Otherwise taking
    // a path slot could race their check for spare capacity.
    async fn observation_slot(
        &self,
        end: Instant,
        active: &impl Fn() -> bool,
    ) -> io::Result<OwnedSemaphorePermit> {
        self.check()?;
        if !active() {
            return Err(stopped());
        }
        let end = end.min(Instant::now() + Duration::from_secs(1));
        let next = self.slots.clone().acquire_owned();
        tokio::pin!(next);
        let acquire = std::future::poll_fn(|cx| {
            let _guard = self.admission.lock().map_err(|_| stopped())?;
            next.as_mut().poll(cx).map_err(|_| stopped())
        });
        let slot = until(end, acquire).await?;
        self.check()?;
        if !active() {
            return Err(stopped());
        }
        if Instant::now() >= end {
            return Err(expired());
        }
        Ok(slot)
    }

    // Reserve the entire set atomically so concurrent listener rotations
    // cannot consume capacity needed to replace a working connection.
    fn acquire(&self, count: usize, spare: u32) -> io::Result<Reservation> {
        self.check()?;
        let count = u32::try_from(count)
            .ok()
            .filter(|n| *n <= self.limit - spare)
            .ok_or(ErrorKind::InvalidInput)?;
        // Check and take only the requested slots. Borrowing the reserve
        // even briefly could reject a concurrent path at full capacity.
        let _admission = self.admission.lock().map_err(|_| stopped())?;
        if self.slots.available_permits() < (count + spare) as usize {
            return Err(ErrorKind::WouldBlock.into());
        }
        let slots = self
            .slots
            .clone()
            .try_acquire_many_owned(count)
            .map_err(|_| ErrorKind::WouldBlock)?;
        // A shutdown that began meanwhile must get these slots back.
        self.check()?;
        Ok(Reservation(slots))
    }
}

/// Slots of one operation that no endpoint uses yet. Each endpoint takes its
/// own and keeps it until closed. Dropping this returns only the unused ones.
struct Reservation(OwnedSemaphorePermit);

impl Reservation {
    fn take(&mut self) -> io::Result<OwnedSemaphorePermit> {
        self.0
            .split(1)
            .ok_or_else(|| io::Error::other("relay reservation exceeded"))
    }
}

/// One profile's operator policy, admission limit and outstanding closes.
/// Call the async methods on the supplied multithreaded runtime with I/O
/// and timers enabled. Keep it running until shutdown completes.
pub struct Connector {
    operators: BTreeMap<u8, RelayUrl>,
    pool: Arc<Pool>,
}

impl Connector {
    /// An empty list disables all destinations. Numbers are stable identifiers.
    /// Never build this list from a message or a discovery response.
    pub fn new(
        runtime: Handle,
        limit: u16,
        operators: impl IntoIterator<Item = (u8, RelayUrl)>,
    ) -> io::Result<Self> {
        Self::with_path_slots(runtime, limit, 0, operators)
    }

    /// Keep a bounded number of additional slots for address observations
    /// and replacements while the original authenticated streams stay open.
    pub fn with_path_slots(
        runtime: Handle,
        limit: u16,
        extra: u16,
        operators: impl IntoIterator<Item = (u8, RelayUrl)>,
    ) -> io::Result<Self> {
        if limit == 0 || !matches!(runtime.runtime_flavor(), RuntimeFlavor::MultiThread) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let limit = limit.checked_add(extra).ok_or(ErrorKind::InvalidInput)?;
        let approved = Self::validate(operators)?;
        Ok(Self {
            operators: approved,
            pool: Arc::new(Pool {
                runtime,
                admission: Mutex::new(()),
                slots: Arc::new(Semaphore::new(limit.into())),
                limit: limit.into(),
                path_slots: extra.into(),
                stopped: watch::channel(false).0,
                close_failed: AtomicBool::new(false),
                names: names::resolver(),
            }),
        })
    }

    fn validate(
        operators: impl IntoIterator<Item = (u8, RelayUrl)>,
    ) -> io::Result<BTreeMap<u8, RelayUrl>> {
        let mut approved = BTreeMap::new();
        let mut destinations = BTreeSet::new();
        for (number, url) in operators {
            if number == 0
                || !valid_relay(&url)
                || !url
                    .signature_canonical()
                    .is_some_and(|key| destinations.insert(key))
                || approved.insert(number, url).is_some()
            {
                return Err(ErrorKind::InvalidInput.into());
            }
        }
        Ok(approved)
    }

    /// Retain the same admission limits and shutdown signal for active streams.
    /// Changes that withdraw an operator require closing the old connector.
    pub fn expanded(
        &self,
        operators: impl IntoIterator<Item = (u8, RelayUrl)>,
    ) -> io::Result<Self> {
        let approved = Self::validate(operators)?;
        if !self
            .operators
            .iter()
            .all(|(number, url)| approved.get(number) == Some(url))
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            operators: approved,
            pool: self.pool.clone(),
        })
    }

    fn destination(&self, route: RelayRoute) -> io::Result<(&RelayUrl, EndpointId)> {
        let url = self.operators.get(&route.number).ok_or_else(denied)?;
        if route.endpoint == [0; 32] {
            return Err(denied());
        }
        let id = EndpointId::from_bytes(&route.endpoint).map_err(|_| denied())?;
        Ok((url, id))
    }

    /// Current headroom for scheduling listener rotation. A snapshot grants
    /// no reservation. Each new operation must still acquire every slot.
    pub fn available_slots(&self) -> usize {
        self.pool
            .slots
            .available_permits()
            .saturating_sub(self.pool.path_slots as usize)
    }

    /// Operator numbers are stable across list revisions and need not be consecutive.
    pub fn operator_numbers(&self) -> impl ExactSizeIterator<Item = u8> + '_ {
        self.operators.keys().copied()
    }

    /// Check both destinations before opening either endpoint.
    pub fn approves(&self, routes: [RelayRoute; 2]) -> bool {
        !*self.pool.stopped.borrow()
            && routes[0].number != routes[1].number
            && routes[0].endpoint != routes[1].endpoint
            && routes
                .into_iter()
                .all(|route| self.destination(route).is_ok())
    }

    /// Register a fresh identity with one approved operator.
    pub async fn listen(&self, number: u8, end: Instant) -> io::Result<Listener> {
        if !self.operators.contains_key(&number) {
            return Err(denied());
        }
        let slot = self.pool.reserve(1)?.take()?;
        self.listen_with(slot, number, end).await
    }

    async fn listen_with(
        &self,
        slot: OwnedSemaphorePermit,
        number: u8,
        end: Instant,
    ) -> io::Result<Listener> {
        let url = self.operators.get(&number).ok_or_else(denied)?;
        self.pool
            .pending(until(end.min(Instant::now() + SETUP), async {
                let (owner, incoming) = self.pool.bind(slot, url, None).await?;
                owner.ready(url).await?;
                self.pool.check()?;
                let route = RelayRoute {
                    number,
                    endpoint: owner.id(),
                };
                Ok(Listener {
                    route,
                    owner: Arc::new(owner),
                    incoming,
                })
            }))
            .await
    }

    /// Connect only to this endpoint. The caller must enforce code lifetime
    /// or discovery expiry again before starting profile authentication.
    /// On a failed probe, `NotConnected` indicates that the local endpoint
    /// lacked a relay connection. A missing friend alone does not establish this.
    pub async fn connect(&self, route: RelayRoute, end: Instant) -> io::Result<Tunnel> {
        self.try_connect(route, end)?.await
    }

    /// Reserve one endpoint before starting a dial. A full pool returns
    /// `WouldBlock` without contacting the operator. Dropping the unpolled
    /// future releases the reservation.
    pub fn try_connect(
        &self,
        route: RelayRoute,
        end: Instant,
    ) -> io::Result<impl Future<Output = io::Result<Tunnel>> + '_> {
        self.destination(route)?;
        let slot = self.pool.reserve(1)?.take()?;
        // The connection future holds the endpoint setup state. Keep it
        // off the caller's stack while racing the two operators.
        Ok(Box::pin(self.connect_with(slot, route, end)))
    }

    async fn connect_with(
        &self,
        slot: OwnedSemaphorePermit,
        route: RelayRoute,
        end: Instant,
    ) -> io::Result<Tunnel> {
        let (url, id) = self.destination(route)?;
        let end = end.min(Instant::now() + SETUP);
        self.pool
            .pending(async {
                let (owner, incoming) = until(end, self.pool.bind(slot, url, Some(id))).await?;
                drop(incoming);
                // A fast rejection can arrive before Iroh reports its relay
                // status. Wait for registration within the same setup budget
                // so that rejection does not disqualify a working operator.
                let result = until(end, async {
                    owner.ready(url).await?;
                    owner.dial(url, id, route).await
                })
                .await;
                self.pool.check()?;
                if result.as_ref().is_err_and(|e| {
                    matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::ConnectionReset)
                }) && !owner.reachable()
                {
                    return Err(ErrorKind::NotConnected.into());
                }
                result
            })
            .await
    }

    /// Cancel pending admission, connect and accept operations. Drop idle
    /// listeners and interrupt or finish streams before shutting down the runtime.
    /// A timeout waiting for slots can be retried without reopening admission.
    /// A shutdown failure is retained, even after all slots have returned.
    pub async fn close(&self, end: Instant) -> io::Result<()> {
        self.pool.stopped.send_replace(true);
        until(end, async {
            let _all = self
                .pool
                .slots
                .acquire_many(self.pool.limit)
                .await
                .map_err(|_| stopped())?;
            if self.pool.close_failed.load(Ordering::Acquire) {
                return Err(io::Error::other("relay endpoint shutdown failed"));
            }
            Ok(())
        })
        .await
    }
}

/// Dropping this handle ends admission without closing an accepted stream.
pub struct Listener {
    route: RelayRoute,
    owner: Arc<Managed>,
    incoming: mpsc::Receiver<Incoming>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.incoming.close();
        if let Ok(incoming) = self.incoming.try_recv() {
            incoming.refuse();
            // The refusal is queued by QUIC. Keep the relay endpoint alive
            // briefly so its final close cannot discard that write.
            let endpoint = (*self.owner).clone();
            self.owner.runtime().spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                drop(endpoint);
            });
        }
    }
}

/// A snapshot source for the application while the listener waits for a peer.
/// Retaining this handle cannot extend the listener or an accepted stream.
#[derive(Clone)]
pub struct ListenerStatus(std::sync::Weak<Managed>);

impl ListenerStatus {
    pub fn is_active(&self) -> bool {
        self.0.upgrade().is_some_and(|owner| owner.active())
    }

    /// The local relay connection may recover while the listener stays active.
    pub fn reachable(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|owner| owner.active() && owner.reachable())
    }
}

impl Listener {
    pub fn status(&self) -> ListenerStatus {
        ListenerStatus(Arc::downgrade(&self.owner))
    }

    pub fn route(&self) -> RelayRoute {
        self.route
    }

    pub fn is_active(&self) -> bool {
        !self.incoming.is_closed() && self.owner.active()
    }

    /// The listener can remain active while its relay reconnects.
    /// This reports the local relay connection, never peer availability.
    pub fn reachable(&self) -> bool {
        self.is_active() && self.owner.reachable()
    }

    /// A single failed handshake does not consume the invitation. Check
    /// `is_active` before advertising the route again. Canceling this
    /// future can discard a handshake already in progress. Give each
    /// listener its own task for the lifetime of the invitation.
    pub async fn accept(&mut self, end: Instant) -> io::Result<Tunnel> {
        self.owner.check()?;
        self.owner
            .pool()
            .pending(async {
                let next = until(end, async {
                    self.incoming.recv().await.ok_or_else(stopped)
                })
                .await?;
                self.owner.check()?;
                let tunnel = until(
                    end.min(Instant::now() + HANDSHAKE),
                    self.owner.accept(next, self.route),
                )
                .await?;
                self.owner.check()?;
                Ok(tunnel)
            })
            .await
    }
}
