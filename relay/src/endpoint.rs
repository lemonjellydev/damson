//! Bind a single relay and retain its slot through final endpoint shutdown.

use super::{
    Pool, Tunnel, backup, denied,
    direct::{Path, PreferDirect},
    reset, stopped,
};
use damson_transport::pairing::RelayRoute;
use iroh::Watcher;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMode, RelayUrl,
    endpoint::{Connection, Incoming, presets},
};
use std::{
    io,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{
    sync::{OwnedSemaphorePermit, mpsc},
    task::JoinHandle,
    time::timeout,
};

pub(super) const ALPN: &[u8] = b"damson-relay/1";
const DIRECT_DRAIN: Duration = Duration::from_secs(6);
const WINDOW: u32 = 262144;

// Sending an ACK for relay traffic over the direct path can delay its
// next ping without renewing the idle timeout. Allow a second interval.
const CONNECTION_PING_MS: u64 = 1000;
const PATH_PING_MS: u64 = 1800;
const PATH_IDLE_MS: u64 = 2400;
const _: () = {
    assert!(CONNECTION_PING_MS < PATH_PING_MS);
    assert!(PATH_PING_MS < PATH_IDLE_MS);
    assert!(2 * CONNECTION_PING_MS < PATH_IDLE_MS);
};

#[derive(Default)]
struct Only {
    primary: Option<EndpointAddr>,
    backup: Option<EndpointAddr>,
}

impl Only {
    fn new(url: &RelayUrl, id: Option<EndpointId>, path: Option<&Path>) -> Self {
        Self {
            primary: id.map(|id| primary_destination(url, id, path)),
            backup: id.and_then(|id| path.map(|p| destination(url, id, Some(p)))),
        }
    }

    fn allows(&self, to: &EndpointAddr, alpn: &[u8]) -> bool {
        (alpn == ALPN && self.primary.as_ref() == Some(to))
            || (alpn == backup::ALPN && self.backup.as_ref() == Some(to))
    }
}

impl std::fmt::Debug for Only {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("approved relay")
    }
}
impl iroh::endpoint::EndpointHooks for Only {
    async fn before_connect<'a>(
        &'a self,
        to: &'a EndpointAddr,
        alpn: &'a [u8],
    ) -> iroh::endpoint::BeforeConnectOutcome {
        use iroh::endpoint::BeforeConnectOutcome as Action;
        if self.allows(to, alpn) {
            Action::Accept
        } else {
            Action::Reject
        }
    }
}

struct Guard {
    url: RelayUrl,
    ep: Endpoint,
    path: Option<Path>,
    pool: Arc<Pool>,
    close: Option<(OwnedSemaphorePermit, JoinHandle<()>)>,
}

impl Guard {
    fn retire(&mut self) -> Option<JoinHandle<bool>> {
        let (permit, task) = self.close.take()?;
        let path = self.path.take();
        let ep = self.ep.clone();
        Some(self.pool.drain(
            permit,
            DIRECT_DRAIN,
            async move {
                ep.close().await;
                task.await.is_ok() && ep.is_closed()
            },
            move || {
                if let Some(path) = path {
                    path.direct.revoke();
                }
            },
        ))
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        drop(self.retire());
    }
}

impl Pool {
    // Iroh marks an endpoint as closing before waiting for QUIC to drain.
    // A second close can return immediately, so the first future must survive
    // both the direct path deadline and cancellation of the caller.
    pub(super) fn drain(
        self: &Arc<Self>,
        permit: OwnedSemaphorePermit,
        grace: Duration,
        shutdown: impl Future<Output = bool> + Send + 'static,
        revoke: impl FnOnce() + Send + 'static,
    ) -> JoinHandle<bool> {
        let pool = self.clone();
        self.runtime.spawn(async move {
            let _slot = permit;
            let mut shutdown = std::pin::pin!(shutdown);
            let result = timeout(grace, &mut shutdown).await;
            revoke();
            let closed = match result {
                Ok(closed) => closed,
                Err(_) => shutdown.await,
            };
            if !closed {
                pool.close_failed.store(true, Ordering::Release);
            }
            closed
        })
    }
}

// The accept task owns only the raw endpoint, never the closing guard.
// Retiring the listener closes its channel. Refuse later attempts while a
// previously accepted stream still needs the same endpoint.
async fn serve(ep: Endpoint, queue: mpsc::Sender<Incoming>) {
    while let Some(incoming) = ep.accept().await {
        if let Err(e) = queue.try_send(incoming) {
            e.into_inner().refuse();
        }
    }
}

const REBIND: Duration = Duration::from_millis(250);
const REBIND_PAUSE: Duration = Duration::from_millis(5);

// Closing an endpoint aborts tasks that share its UDP socket without waiting
// for them, so the port can stay in use briefly after shutdown. The observed
// mapping belongs to this port. Wait for it instead of binding another one.
// The caller bounds the entire observation.
pub(super) async fn rebind(
    at: std::net::SocketAddrV4,
    active: &impl Fn() -> bool,
) -> io::Result<tokio::net::UdpSocket> {
    let limit = tokio::time::Instant::now() + REBIND;
    loop {
        if !active() {
            return Err(stopped());
        }
        match tokio::net::UdpSocket::bind(at).await {
            Err(e)
                if e.kind() == io::ErrorKind::AddrInUse && tokio::time::Instant::now() < limit =>
            {
                tokio::time::sleep(REBIND_PAUSE).await;
            }
            result => return result,
        }
    }
}

#[derive(Clone)]
pub(super) struct Managed(Arc<Guard>);

impl super::Connector {
    /// Ask the authenticated session's operator for the external mapping of
    /// one fresh IPv4 socket. The observation endpoint has no application ALPN,
    /// peer lookup, port mapping or peer dialer. It must release its socket
    /// before the address can be offered on the existing encrypted stream.
    /// Check the caller's authorization again after waiting for capacity.
    pub fn observe(
        &self,
        number: u8,
        end: std::time::Instant,
        public: fn(std::net::Ipv4Addr) -> bool,
        active: impl Fn() -> bool,
    ) -> io::Result<super::direct::Candidate> {
        let url = self
            .operators
            .get(&number)
            .filter(|url| url.scheme() == "https")
            .ok_or_else(denied)?;
        self.pool.runtime.block_on(self.pool.pending(super::until(
            end,
            self.pool.observation(url, public, active, end),
        )))
    }
}

impl Pool {
    async fn observation(
        self: &Arc<Self>,
        url: &RelayUrl,
        public: fn(std::net::Ipv4Addr) -> bool,
        active: impl Fn() -> bool,
        end: std::time::Instant,
    ) -> io::Result<super::direct::Candidate> {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
        let permit = self.observation_slot(end, &active).await?;
        let host = url.host_str().ok_or_else(denied)?;
        let ip = self
            .names
            .lookup_ipv4(host, Duration::from_secs(2))
            .await
            .map_err(|_| denied())?
            .find_map(|ip| match ip {
                IpAddr::V4(ip) if public(ip) => Some(ip),
                _ => None,
            })
            .ok_or_else(denied)?;
        if !active() {
            return Err(stopped());
        }
        let port = iroh::RelayConfig::from(url.clone())
            .quic
            .ok_or_else(denied)?
            .port;
        let route = super::direct::Route::new(SocketAddrV4::new(ip, port))?;
        let ep = Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::UNSPECIFIED, 0))
            .map_err(|_| denied())?
            .clear_address_lookup()
            .alpns(Vec::new())
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .net_report_config(iroh::NetReportConfig::minimal())
            .dns_resolver(super::names::fixed(host, ip))
            .relay_mode(RelayMode::custom([url.clone()]))
            .hooks(Only::default())
            .bind()
            .await
            .map_err(|_| io::ErrorKind::AddrNotAvailable)?;
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let task = self.runtime.spawn(serve(ep.clone(), tx));
        let mut guard = Guard {
            ep,
            path: None,
            pool: self.clone(),
            url: url.clone(),
            close: Some((permit, task)),
        };
        let sockets = guard.ep.bound_sockets();
        let [SocketAddr::V4(bound)] = sockets.as_slice() else {
            return Err(denied());
        };
        if !bound.ip().is_unspecified() || bound.port() < 1024 {
            return Err(denied());
        }
        let report = guard.ep.net_report().initialized().await;
        let observed = report
            .global_v4
            .filter(|_| report.udp_v4 && report.mapping_varies_by_dest_ipv4 != Some(true))
            .ok_or_else(denied)?;
        let closing = guard.retire().ok_or_else(stopped)?;
        drop(guard);
        if !closing.await.map_err(|_| stopped())? {
            return Err(stopped());
        }
        let socket = rebind(*bound, &active).await?;
        super::direct::Candidate::new(socket, observed, route)
    }

    pub(super) async fn bind(
        self: &Arc<Self>,
        permit: OwnedSemaphorePermit,
        url: &RelayUrl,
        to: Option<EndpointId>,
    ) -> io::Result<(Managed, mpsc::Receiver<Incoming>)> {
        self.bind_routed(permit, url, to, None).await
    }

    pub(super) async fn bind_routed(
        self: &Arc<Self>,
        permit: OwnedSemaphorePermit,
        url: &RelayUrl,
        to: Option<EndpointId>,
        path: Option<(iroh::SecretKey, Path)>,
    ) -> io::Result<(Managed, mpsc::Receiver<Incoming>)> {
        self.check()?;
        let mut config = iroh::NetReportConfig::default();
        config.captive_portal_check = false;
        let quic = iroh::endpoint::QuicTransportConfig::builder()
            .max_concurrent_bidi_streams(if to.is_none() {
                1u32.into()
            } else {
                0u32.into()
            })
            .max_concurrent_uni_streams(0u32.into())
            .datagram_receive_buffer_size(None)
            .datagram_send_buffer_size(0)
            .stream_receive_window(WINDOW.into())
            .receive_window(WINDOW.into())
            .send_window(WINDOW.into());
        let builder = Endpoint::builder(presets::Minimal)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .net_report_config(config)
            .dns_resolver(self.names.clone())
            .clear_ip_transports()
            .clear_address_lookup()
            .alpns(match (to, &path) {
                (Some(_), _) => Vec::new(),
                (None, None) => vec![ALPN.to_vec()],
                (None, Some(_)) => vec![ALPN.to_vec(), backup::ALPN.to_vec()],
            })
            .relay_mode(RelayMode::custom([url.clone()]));
        let (builder, path) = if let Some((key, path)) = path {
            let quic = quic
                .mtu_discovery_config(None)
                // Only `backup` sends datagrams. They are empty and never read.
                .datagram_receive_buffer_size(Some(64))
                // Ping both paths together when idle. Per-path pings still
                // run when traffic on one path delays the connection timer.
                .keep_alive_interval(Duration::from_millis(CONNECTION_PING_MS))
                .default_path_keep_alive_interval(Duration::from_millis(PATH_PING_MS))
                .default_path_max_idle_timeout(Duration::from_millis(PATH_IDLE_MS));
            (
                builder
                    .secret_key(key)
                    .transport_config(quic.build())
                    .add_custom_transport(Arc::new(path.direct.clone()))
                    .path_selector(Arc::new(PreferDirect(path.direct.session.clone()))),
                Some(path),
            )
        } else {
            (builder.transport_config(quic.build()), None)
        };
        let approved = Only::new(url, to, path.as_ref());
        let ep = builder
            .hooks(approved)
            .bind()
            .await
            .map_err(|_| io::ErrorKind::AddrNotAvailable)?;
        let (tx, rx) = mpsc::channel(1);
        let task = self.runtime.spawn(serve(ep.clone(), tx));
        let owner = Managed(Arc::new(Guard {
            ep,
            path,
            pool: self.clone(),
            url: url.clone(),
            close: Some((permit, task)),
        }));
        owner.validate(url)?;
        Ok((owner, rx))
    }
}

// A relay that wins the first QUIC exchange can leave the connection
// without a custom path. Add the approved relay after the direct handshake.
fn primary_destination(url: &RelayUrl, id: EndpointId, path: Option<&Path>) -> EndpointAddr {
    match path {
        Some(p) => {
            EndpointAddr::new(id).with_addrs([iroh::TransportAddr::Custom(p.direct.peer.clone())])
        }
        None => destination(url, id, None),
    }
}

pub(super) fn destination(url: &RelayUrl, id: EndpointId, path: Option<&Path>) -> EndpointAddr {
    let addr = EndpointAddr::new(id).with_relay_url(url.clone());
    if let Some(path) = path {
        addr.with_addrs([iroh::TransportAddr::Custom(path.direct.peer.clone())])
    } else {
        addr
    }
}

impl Managed {
    pub(super) fn endpoint(&self) -> Endpoint {
        self.0.ep.clone()
    }
    pub(super) fn path(&self) -> Option<&Path> {
        self.0.path.as_ref()
    }
    fn check_paths(&self, c: &Connection) -> io::Result<()> {
        if self.path().is_some_and(|p| p.peer != c.remote_id()) {
            return Err(denied());
        }
        let allowed = destination(&self.0.url, c.remote_id(), self.path());
        let paths = c.paths();
        if paths.is_empty()
            || paths
                .iter()
                .any(|p| !allowed.addrs.contains(p.remote_addr()))
        {
            return Err(denied());
        }
        Ok(())
    }

    pub(super) fn pool(&self) -> &Pool {
        &self.0.pool
    }
    pub(super) fn reachable(&self) -> bool {
        self.0
            .ep
            .home_relay_status()
            .get()
            .iter()
            .any(|s| s.url() == &self.0.url && s.is_connected())
    }

    pub(super) fn id(&self) -> [u8; 32] {
        *self.0.ep.id().as_bytes()
    }
    pub(super) fn runtime(&self) -> tokio::runtime::Handle {
        self.0.pool.runtime.clone()
    }
    pub(super) fn active(&self) -> bool {
        !self.0.ep.is_closed()
            && !*self.0.pool.stopped.borrow()
            && self
                .0
                .close
                .as_ref()
                .is_some_and(|(_, task)| !task.is_finished())
    }
    pub(super) fn check(&self) -> io::Result<()> {
        self.0.pool.check()?;
        if !self.active() {
            return Err(stopped());
        }
        Ok(())
    }
    fn validate(&self, url: &RelayUrl) -> io::Result<()> {
        self.check()?;
        let ep = &self.0.ep;
        let addr = ep.addr();
        if !ep.bound_sockets().is_empty()
            || addr.ip_addrs().next().is_some()
            || addr.relay_urls().any(|u| u != url)
        {
            return Err(denied());
        }
        Ok(())
    }
    pub(super) async fn ready(&self, url: &RelayUrl) -> io::Result<()> {
        self.0.ep.online().await;
        self.validate(url)?;
        if !self.0.ep.addr().relay_urls().eq([url]) {
            return Err(denied());
        }
        Ok(())
    }

    /// Stop periodic latency checks after the direct and relay paths open.
    /// This endpoint has one approved relay. Removing it from Iroh's map
    /// leaves the existing QUIC path in use and clears home relay status.
    /// Listeners still need that status to accept new connections.
    pub(super) async fn end_relay_reports(&self) -> io::Result<Arc<RelayConfig>> {
        self.0
            .ep
            .remove_relay(&self.0.url)
            .await
            .ok_or_else(stopped)
    }

    pub(super) async fn accept(&self, incoming: Incoming, route: RelayRoute) -> io::Result<Tunnel> {
        if route.endpoint != self.id() {
            return Err(denied());
        }
        let c = incoming.await.map_err(|_| reset())?;
        if c.alpn() != ALPN {
            return Err(denied());
        }
        self.check_paths(&c)?;
        // The probe is the caller's first stream write. Once QUIC is up,
        // reserve time for a second caller if the first sends nothing.
        let (mut tx, rx, nonce) = timeout(Duration::from_secs(2), async {
            let (tx, mut rx) = c.accept_bi().await.map_err(|_| reset())?;
            let mut nonce = [0; 32];
            rx.read_exact(&mut nonce).await.map_err(|_| reset())?;
            Ok::<_, io::Error>((tx, rx, nonce))
        })
        .await
        .map_err(|_| super::expired())??;
        self.check_paths(&c)?;
        // The authenticated worker has already admitted a replacement.
        // Its caller needs the echo before either side can report readiness
        // on the original connection. Defer all other echoes until admission.
        let probe = if self.path().is_some() {
            tx.write_all(&nonce).await.map_err(|_| reset())?;
            None
        } else {
            Some(nonce)
        };
        Ok(Tunnel::new(self.clone(), route, c, tx, rx, probe))
    }

    pub(super) async fn dial(
        &self,
        url: &RelayUrl,
        id: EndpointId,
        route: RelayRoute,
    ) -> io::Result<Tunnel> {
        let c = self
            .0
            .ep
            .connect(primary_destination(url, id, self.path()), ALPN)
            .await
            .map_err(|_| reset())?;
        if c.remote_id() != id {
            return Err(denied());
        }
        self.validate(url)?;
        self.check_paths(&c)?;
        let (mut tx, mut rx) = c.open_bi().await.map_err(|_| reset())?;
        // Only the route chosen after this echo starts contact authentication.
        let nonce = iroh::SecretKey::generate().public();
        tx.write_all(nonce.as_bytes()).await.map_err(|_| reset())?;
        let mut reply = [0; 32];
        rx.read_exact(&mut reply).await.map_err(|_| reset())?;
        if &reply != nonce.as_bytes() {
            return Err(denied());
        }
        self.check_paths(&c)?;
        if let Some(path) = self.path() {
            // Only the client can add the relay path to this connection.
            path.direct
                .session
                .set(c.weak_handle())
                .map_err(|_| denied())?;
        }
        Ok(Tunnel::new(self.clone(), route, c, tx, rx, None))
    }
}
