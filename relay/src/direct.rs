//! A single QUIC path for a pair of temporary endpoints.
//!
//! The transport addresses select slots. They never contain IP addresses.
//! Only the owner of the socket can supply its fixed, approved destination.

use iroh::endpoint::WeakConnectionHandle;
use iroh::endpoint::transports::{
    Addr, CustomEndpoint, CustomSender, CustomTransport, PathSelection, PathSelectionContext,
    PathSelector, RecvInfo, Transmit,
};
use iroh_base::CustomAddr;
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, ready};
use tokio::{io::ReadBuf, net::UdpSocket, sync::Notify};

use super::{Connector, Tunnel, backup, denied, reset, stopped, until};
use damson_transport::{Rendezvous, Role, pairing::RelayRoute};
use iroh::{EndpointId, SecretKey};
use std::future::poll_fn;
use std::net::SocketAddrV4;
use std::time::{Duration, Instant};
pub(super) struct Path {
    pub(super) direct: Direct,
    pub(super) peer: EndpointId,
}

fn transient(e: &io::Error) -> bool {
    use io::ErrorKind::*;
    matches!(
        e.kind(),
        ConnectionRefused
            | ConnectionReset
            | HostUnreachable
            | NetworkUnreachable
            | NetworkDown
            | WouldBlock
            | Interrupted
            | TimedOut
    ) || cfg!(windows) && matches!(e.raw_os_error(), Some(10040 | 10052 | 10055))
        || cfg!(target_os = "macos") && e.raw_os_error() == Some(55)
}

// The system had no descriptor or buffer for the check itself. This says
// nothing about the network route.
fn exhausted(e: &io::Error) -> bool {
    match e.raw_os_error() {
        Some(23 | 24) => cfg!(unix),
        Some(55) => cfg!(target_os = "macos"),
        Some(10024 | 10055) => cfg!(windows),
        _ => false,
    }
}

const KIND: u64 = 0x44414d01;

// A connected UDP socket selects a source without transmitting. Ask the
// system again before a send rather than pinning a physical interface that
// could outlive a VPN transition. A source change permanently retires the path.
fn source(to: SocketAddrV4) -> io::Result<std::net::Ipv4Addr> {
    let socket = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect(to)?;
    let SocketAddr::V4(local) = socket.local_addr()? else {
        return Err(denied());
    };
    if local.ip().is_unspecified() {
        return Err(denied());
    }
    Ok(*local.ip())
}

#[derive(Clone, Copy)]
pub(super) struct Route {
    operator: SocketAddrV4,
    source: std::net::Ipv4Addr,
}

impl Route {
    pub(super) fn new(operator: SocketAddrV4) -> io::Result<Self> {
        Ok(Self {
            operator,
            source: source(operator)?,
        })
    }

    fn unchanged(&self) -> bool {
        source(self.operator).is_ok_and(|ip| ip == self.source)
    }

    fn allows(&self, peer: SocketAddrV4) -> io::Result<bool> {
        Ok(source(self.operator)? == self.source && source(peer)? == self.source)
    }

    fn destination(&self, peer: SocketAddrV4) -> bool {
        peer.ip() != self.operator.ip()
            && peer.ip() != &self.source
            && self.allows(peer).unwrap_or(false)
    }
}

#[derive(Clone)]
pub(super) struct Direct {
    route: Route,
    socket: Arc<Mutex<Option<UdpSocket>>>,
    destination: SocketAddrV4,
    local: n0_watcher::Watchable<Vec<CustomAddr>>,
    pub(super) peer: CustomAddr,
    /// Set on the side that can add paths to the session.
    pub(super) session: Arc<OnceLock<WeakConnectionHandle>>,
}

impl std::fmt::Debug for Direct {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("direct path")
    }
}

impl Direct {
    fn new(
        socket: Arc<Mutex<Option<UdpSocket>>>,
        destination: SocketAddrV4,
        route: Route,
        client: bool,
    ) -> Self {
        let local = CustomAddr::from_parts(KIND, &[u8::from(client)]);
        let peer = CustomAddr::from_parts(KIND, &[u8::from(!client)]);
        Self {
            socket,
            destination,
            route,
            local: n0_watcher::Watchable::new(vec![local]),
            peer,
            session: Arc::default(),
        }
    }

    // Serialize revocation with each nonblocking send. A previously polled
    // sender cannot send a queued datagram after this returns.
    pub(super) fn revoke(&self) {
        self.socket.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

impl CustomTransport for Direct {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        Ok(Box::new(self.clone()))
    }
}

impl CustomEndpoint for Direct {
    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>> {
        self.local.watch()
    }

    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(self.clone())
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        let (Some(buffer), Some(meta), Some(info)) =
            (bufs.first_mut(), metas.first_mut(), infos.first_mut())
        else {
            return Poll::Ready(Err(io::ErrorKind::InvalidInput.into()));
        };
        // Yield regularly even when an unrelated sender keeps the socket readable.
        for _ in 0..16 {
            let guard = self.socket.lock().map_err(|_| super::stopped())?;
            let Some(socket) = guard.as_ref() else {
                return Poll::Pending;
            };
            let mut data = ReadBuf::new(buffer);
            let from = match ready!(socket.poll_recv_from(cx, &mut data)) {
                Ok(from) => from,
                Err(error) if transient(&error) => continue,
                Err(_) => {
                    drop(guard);
                    self.revoke();
                    return Poll::Pending;
                }
            };
            let len = data.filled().len();
            if from != SocketAddr::V4(self.destination) || len == 0 || len > 1200 {
                continue;
            }
            meta.len = len;
            meta.stride = len;
            *info = RecvInfo::new(self.peer.clone(), None);
            return Poll::Ready(Ok(1));
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

// A delayed socket error can refer to an earlier UDP datagram. Retry
// only failed writes and bound the work before reporting packet loss.
fn send_datagram(mut send: impl FnMut() -> io::Result<usize>) -> io::Result<usize> {
    for _ in 0..2 {
        match send() {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            result => return result,
        }
    }
    send()
}

impl CustomSender for Direct {
    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        addr == &self.peer
    }

    fn poll_send(
        &self,
        _: &mut Context<'_>,
        dst: &CustomAddr,
        _: Option<&CustomAddr>,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        let data = transmit.contents;
        if !self.is_valid_send_addr(dst)
            || transmit.segment_size.is_some_and(|size| size < data.len())
            || data.len() > 1200
        {
            return Poll::Ready(Err(io::ErrorKind::InvalidInput.into()));
        }
        let guard = self.socket.lock().map_err(|_| super::stopped())?;
        // A lost datagram must not take down the independent relay path.
        let Some(socket) = guard.as_ref() else {
            return Poll::Ready(Ok(()));
        };
        match self.route.allows(self.destination) {
            Ok(true) => {}
            // Never send without the check. Count this datagram as lost and
            // keep the path for the next one.
            Err(e) if exhausted(&e) => return Poll::Ready(Ok(())),
            _ => {
                drop(guard);
                self.revoke();
                return Poll::Ready(Ok(()));
            }
        }
        let len = match send_datagram(|| socket.try_send_to(data, self.destination.into())) {
            Ok(n) => n,
            Err(error) if transient(&error) => return Poll::Ready(Ok(())),
            Err(_) => {
                drop(guard);
                self.revoke();
                return Poll::Ready(Ok(()));
            }
        };
        Poll::Ready(if len == data.len() {
            Ok(())
        } else {
            Err(io::ErrorKind::WriteZero.into())
        })
    }
}

#[derive(Debug)]
pub(super) struct PreferDirect(pub(super) Arc<OnceLock<WeakConnectionHandle>>);
impl PathSelector for PreferDirect {
    fn select(&self, paths: &PathSelectionContext<'_>) -> PathSelection {
        let mut choice = PathSelection::none();
        let direct = paths
            .paths()
            .find(|p| matches!(p.network_path().remote(), Addr::Custom(a) if a.id()==KIND));
        let relay = paths.paths().find(|p| p.network_path().is_relay());
        // Iroh opens the selected path on every connection to this peer that
        // lacks it. When a second connection has proved the relay, select it
        // until the session has it too. Acknowledgments only use the selected
        // path, so a longer selection would let the direct path time out.
        let session = self.0.get().and_then(WeakConnectionHandle::upgrade);
        let next = if session.is_some_and(|c| backup::missing(&c)) {
            relay.or(direct)
        } else {
            direct.or(relay)
        };
        if let Some(p) = next {
            choice.set(&p);
        }
        choice
    }
}

/// A socket and its observed address, obtained for one authenticated contact.
/// Never reuse this socket or its network mapping across attempts.
pub struct Candidate {
    route: Route,
    socket: Arc<Mutex<Option<UdpSocket>>>,
    observed: SocketAddrV4,
    interrupted: Arc<Notify>,
}

// Only one stage is pending at a time. notify_one stores a permit if a
// contact is withdrawn between the UDP proof and the QUIC handshake.
async fn while_candidate_active<T>(
    interrupted: &Notify,
    work: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    tokio::select! {
        biased;
        _ = interrupted.notified() => Err(stopped()),
        result = work => result,
    }
}

impl Candidate {
    pub fn observed(&self) -> SocketAddrV4 {
        self.observed
    }

    pub(super) fn new(socket: UdpSocket, observed: SocketAddrV4, route: Route) -> io::Result<Self> {
        if !route.unchanged()
            || !socket.local_addr()?.is_ipv4()
            || socket.peer_addr().is_ok()
            || observed.port() < 1024
        {
            return Err(denied());
        }
        Ok(Self {
            socket: Arc::new(Mutex::new(Some(socket))),
            route,
            observed,
            interrupted: Arc::default(),
        })
    }

    /// Retire the candidate when the approval or network route changes.
    /// The handle also closes the path after a successful connection.
    pub fn interrupt(&self) -> impl FnOnce() + Send + 'static {
        let handle = Arc::downgrade(&self.socket);
        let interrupted = self.interrupted.clone();
        move || {
            if let Some(socket) = handle.upgrade() {
                socket.lock().unwrap_or_else(|e| e.into_inner()).take();
            }
            interrupted.notify_one();
        }
    }

    fn send(
        &self,
        cx: &mut Context<'_>,
        remote: SocketAddrV4,
        bytes: &[u8; 32],
    ) -> Poll<io::Result<()>> {
        let guard = self.socket.lock().map_err(|_| stopped())?;
        let socket = guard.as_ref().ok_or_else(stopped)?;
        if !self.route.allows(remote)? {
            return Poll::Ready(Err(denied()));
        }
        let n = ready!(socket.poll_send_to(cx, bytes, remote.into()))?;
        if n != bytes.len() {
            return Poll::Ready(Err(reset()));
        }
        Poll::Ready(Ok(()))
    }

    fn receive(
        &self,
        cx: &mut Context<'_>,
        remote: SocketAddrV4,
        sent: &[u8; 32],
    ) -> Poll<io::Result<[u8; 32]>> {
        let mut bytes = [0; 33];
        for _ in 0..16 {
            let guard = self.socket.lock().map_err(|_| stopped())?;
            let socket = guard.as_ref().ok_or_else(stopped)?;
            let mut data = ReadBuf::new(&mut bytes);
            let from = match ready!(socket.poll_recv_from(cx, &mut data)) {
                Ok(a) => a,
                Err(e) if transient(&e) => continue,
                Err(e) => return Poll::Ready(Err(e)),
            };
            if from == SocketAddr::V4(remote) && data.filled().len() == 32 && data.filled() != sent
            {
                let mut value = [0; 32];
                value.copy_from_slice(data.filled());
                return Poll::Ready(Ok(value));
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    // Never reply on UDP. Ignore echoes and confirm receipt only on the
    // authenticated relay session.
    async fn challenge(&self, remote: SocketAddrV4, value: [u8; 32]) -> io::Result<[u8; 32]> {
        let mut received = None;
        for pause in [100, 200, 450] {
            if let Err(e) = poll_fn(|cx| self.send(cx, remote, &value)).await
                && !transient(&e)
                && !exhausted(&e)
            {
                return Err(e);
            }
            if received.is_some() {
                break;
            }
            if let Ok(result) = tokio::time::timeout(
                Duration::from_millis(pause),
                poll_fn(|cx| self.receive(cx, remote, &value)),
            )
            .await
            {
                received = Some(result?);
            }
        }
        received.ok_or_else(super::expired)
    }
}

fn encode(addr: SocketAddrV4, peer: EndpointId) -> [u8; 38] {
    let mut data = [0; 38];
    data[..4].copy_from_slice(&addr.ip().octets());
    data[4..6].copy_from_slice(&addr.port().to_be_bytes());
    data[6..].copy_from_slice(peer.as_bytes());
    data
}

fn decode(data: [u8; 38]) -> Option<(SocketAddrV4, EndpointId)> {
    let addr = SocketAddrV4::new(
        [data[0], data[1], data[2], data[3]].into(),
        u16::from_be_bytes([data[4], data[5]]),
    );
    if addr.port() < 1024 || data[6..] == [0; 32] {
        return None;
    }
    Some((
        addr,
        EndpointId::from_bytes(data[6..].try_into().ok()?).ok()?,
    ))
}

// Limit the initial exchange even when the relay is also unresponsive.
// A verified direct stream can wait longer for its backup to open.
const DIRECT_EXCHANGE: Duration = Duration::from_secs(3);
const PATH_SETUP: Duration = Duration::from_secs(6);

impl Connector {
    /// Called only after mutual approval on a blocking worker.
    /// Policy must authorize exactly one destination independently of the
    /// peer's claim. A missing candidate on either side keeps the relay.
    pub fn prepare_path(
        &self,
        control: &mut Rendezvous<'_>,
        local: Option<Candidate>,
        approve: impl FnOnce(SocketAddrV4) -> bool,
        end: Instant,
    ) -> io::Result<Option<Tunnel>> {
        let number = control.operator();
        let role = control.role();
        if !self.operators.contains_key(&number) {
            return Err(denied());
        }
        let end = end.min(control.attempt_deadline());
        if !control
            .agree(local.as_ref().is_some_and(|c| c.route.unchanged()) && end > Instant::now())?
        {
            return Ok(None);
        }
        let key = SecretKey::generate();
        let data = local
            .as_ref()
            .map(|c| encode(c.observed, key.public()))
            .unwrap_or([0; 38]);
        let remote = control.exchange(data)?;
        let Some(local) = local else {
            return Err(denied());
        };
        let approved = decode(remote).filter(|(addr, id)| {
            *id != key.public()
                && *addr != local.observed
                && approve(*addr)
                && local.route.destination(*addr)
        });
        if !control.agree(approved.is_some())? {
            return Ok(None);
        }
        let (addr, id) = approved.ok_or_else(denied)?;
        let token = control.challenge()?;
        let runtime = &self.pool.runtime;
        let got = runtime
            .block_on(self.pool.pending(until(
                end.min(Instant::now() + Duration::from_secs(1)),
                while_candidate_active(&local.interrupted, local.challenge(addr, token)),
            )))
            .ok();
        if !control.verify_path(token, got)? {
            return Ok(None);
        }
        let path = Path {
            direct: Direct::new(
                local.socket,
                addr,
                local.route,
                matches!(role, Role::Client),
            ),
            peer: id,
        };
        let end = end.min(Instant::now() + PATH_SETUP);
        let setup = while_candidate_active(
            &local.interrupted,
            self.connect_path(key, path, number, role),
        );
        Ok(runtime.block_on(self.pool.pending(until(end, setup))).ok())
    }

    async fn connect_path(
        &self,
        key: SecretKey,
        path: Path,
        number: u8,
        role: Role,
    ) -> io::Result<Tunnel> {
        let exchange_end = Instant::now() + DIRECT_EXCHANGE;
        let id = path.peer;
        let destination = self.operators.get(&number).ok_or_else(denied)?;
        let slot = self.pool.path_slot()?;
        let client = matches!(role, Role::Client);
        let bind =
            self.pool
                .bind_routed(slot, destination, client.then_some(id), Some((key, path)));
        let (owner, mut incoming) = until(exchange_end, bind).await?;
        let route = RelayRoute {
            number,
            endpoint: if client { *id.as_bytes() } else { owner.id() },
        };
        // Register with the relay while the proved socket starts QUIC.
        let open = async {
            if client {
                owner.dial(destination, id, route).await
            } else {
                let next = incoming.recv().await.ok_or_else(stopped)?;
                owner.accept(next, route).await
            }
        };
        // Answer backup requests only after registration. Otherwise the
        // relay can drop the client's first packets to this endpoint.
        let ((), tunnel) = tokio::try_join!(owner.ready(destination), until(exchange_end, open))?;
        if client {
            if !tunnel.request_backup(destination).await {
                return Err(stopped());
            }
            tunnel.wait_for_paths().await?;
        } else {
            tokio::select! {
                result = tunnel.wait_for_paths() => result?,
                () = backup::answer(&mut incoming, id) => return Err(stopped()),
            }
        }
        let relay = owner.end_relay_reports().await?;
        tunnel.keep_backup(relay, incoming);
        Ok(tunnel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn a_changed_route_invalidates_the_socket_before_sending() {
        let local = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 54001);
        let mut route = Route::new(local).unwrap();
        assert!(route.allows(local).unwrap());
        assert!(!route.destination(local));
        route.source = Ipv4Addr::UNSPECIFIED;
        assert!(!route.allows(local).unwrap());
    }

    #[test]
    fn a_failed_check_is_not_a_changed_route() {
        let error = io::Error::from_raw_os_error;
        let full = if cfg!(windows) { 10024 } else { 24 };
        assert!(exhausted(&error(full)));
        assert!(!exhausted(&denied()));
        assert!(!exhausted(&io::ErrorKind::NetworkUnreachable.into()));
    }

    #[test]
    fn a_backup_request_leaves_the_direct_session_in_place() -> io::Result<()> {
        use damson_transport::RelayStream;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        // The operator accepts TCP connections but never answers.
        let operator = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, operator.local_addr()?.port());
        let url: iroh::RelayUrl = format!("http://{at}/").parse().unwrap();
        let pool = || Connector::with_path_slots(rt.handle().clone(), 1, 1, [(1, url.clone())]);
        let (a, b) = (pool()?, pool()?);
        let end = Instant::now() + Duration::from_secs(10);
        let (mut client, mut server) = rt.block_on(async {
            let bind = || UdpSocket::bind((Ipv4Addr::LOCALHOST, 0));
            let (x, y) = (bind().await?, bind().await?);
            let (SocketAddr::V4(ax), SocketAddr::V4(ay)) = (x.local_addr()?, y.local_addr()?)
            else {
                unreachable!()
            };
            let (kx, ky) = (SecretKey::generate(), SecretKey::generate());
            let (ix, iy) = (kx.public(), ky.public());
            let path = |socket, to, client, peer| {
                let socket = Arc::new(Mutex::new(Some(socket)));
                let direct = Direct::new(socket, to, Route::new(at)?, client);
                Ok::<_, io::Error>(Path { direct, peer })
            };
            let (px, py) = (path(x, ay, true, iy)?, path(y, ax, false, ix)?);
            let (sx, sy) = (a.pool.path_slot()?, b.pool.path_slot()?);
            let (cx, rx) = a
                .pool
                .bind_routed(sx, &url, Some(iy), Some((kx, px)))
                .await?;
            let (cy, mut ry) = b.pool.bind_routed(sy, &url, None, Some((ky, py))).await?;
            // The primary handshake must start on the proved socket. Only
            // the backup protocol can request the additional relay path.
            let both = super::super::endpoint::destination(&url, iy, cx.path());
            let rejected = cx
                .endpoint()
                .connect_with_opts(both, super::super::endpoint::ALPN, Default::default())
                .await;
            assert!(matches!(
                rejected,
                Err(iroh::endpoint::ConnectWithOptsError::LocallyRejected { .. })
            ));
            let route = RelayRoute {
                number: 1,
                endpoint: *iy.as_bytes(),
            };
            let (client, server) = tokio::try_join!(cx.dial(&url, iy, route), async {
                cy.accept(ry.recv().await.ok_or_else(stopped)?, route).await
            })?;
            // The caller owns the setup deadline. A direct stream alone is
            // insufficient, and a late relay can still become available.
            let wait =
                tokio::time::timeout(Duration::from_millis(850), client.wait_for_paths()).await;
            assert!(
                wait.is_err(),
                "path wait finished before the caller's deadline"
            );
            let relay = cx.end_relay_reports().await?;
            client.keep_backup(relay.clone(), rx);
            server.keep_backup(relay, ry);
            Ok::<_, io::Error>((client, server))
        })?;
        assert!(rt.block_on(client.request_backup(&url)));
        assert!(!rt.block_on(server.request_backup(&url)));
        let mut data = [0; 5];
        client.write_until(b"hello", end)?;
        assert_eq!(server.read_until(&mut data, end)?, 5);
        assert_eq!(&data, b"hello");
        // The background tasks must not keep an ended session or its slot.
        drop((client, server));
        rt.block_on(async { tokio::try_join!(a.close(end), b.close(end)) })?;
        assert!(Instant::now() < end);
        Ok(())
    }

    #[test]
    fn a_silent_peer_does_not_consume_the_backup_window() -> io::Result<()> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let relay = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, relay.local_addr()?.port());
        let url = format!("http://{at}/").parse().unwrap();
        let connector = Connector::with_path_slots(rt.handle().clone(), 1, 1, [(1, url)])?;
        rt.block_on(async {
            let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let silent = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let SocketAddr::V4(to) = silent.local_addr()? else {
                unreachable!()
            };
            let socket = Arc::new(Mutex::new(Some(client)));
            let path = Path {
                direct: Direct::new(socket, to, Route::new(at)?, true),
                peer: SecretKey::generate().public(),
            };
            let pending = connector.connect_path(SecretKey::generate(), path, 1, Role::Client);
            let result = tokio::time::timeout(Duration::from_secs(5), pending).await;
            assert!(matches!(result, Ok(Err(e)) if e.kind() == io::ErrorKind::TimedOut));
            let packet =
                tokio::time::timeout(Duration::from_secs(1), silent.recv_from(&mut [0; 1200]))
                    .await;
            assert!(matches!(packet, Ok(Ok((1.., _)))));
            connector
                .close(Instant::now() + Duration::from_secs(8))
                .await
        })
    }

    #[test]
    fn retiring_a_candidate_interrupts_setup_before_or_during_a_wait() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let SocketAddr::V4(here) = socket.local_addr().unwrap() else {
                unreachable!()
            };
            let candidate = Candidate::new(socket, here, Route::new(here).unwrap()).unwrap();
            let interrupt = candidate.interrupt();
            let waiting = while_candidate_active(
                &candidate.interrupted,
                std::future::pending::<io::Result<()>>(),
            );
            let cancel = async {
                tokio::task::yield_now().await;
                interrupt();
            };
            let (result, ()) = tokio::join!(
                tokio::time::timeout(Duration::from_millis(500), waiting),
                cancel
            );
            assert_eq!(
                result.unwrap().unwrap_err().kind(),
                io::ErrorKind::ConnectionAborted
            );
            assert!(candidate.socket.lock().unwrap().is_none());

            candidate.interrupt()();
            let ready = while_candidate_active(&candidate.interrupted, async { Ok(()) });
            assert_eq!(
                ready.await.unwrap_err().kind(),
                io::ErrorKind::ConnectionAborted
            );
        });
    }

    #[test]
    fn a_udp_echo_does_not_confirm_the_destination() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let make = || UdpSocket::bind((Ipv4Addr::LOCALHOST, 0));
            let local = make().await.unwrap();
            let remote = make().await.unwrap();
            let SocketAddr::V4(here) = local.local_addr().unwrap() else {
                unreachable!()
            };
            let SocketAddr::V4(there) = remote.local_addr().unwrap() else {
                unreachable!()
            };
            let candidate = Candidate::new(local, here, Route::new(here).unwrap()).unwrap();
            let echo = async {
                for _ in 0..3 {
                    let mut buf = [0; 33];
                    let (n, sender) = remote.recv_from(&mut buf).await.unwrap();
                    assert_eq!(sender, SocketAddr::V4(here));
                    assert_eq!(n, 32);
                    remote.send_to(&buf[..n], here).await.unwrap();
                }
            };
            let (answer, replies) = tokio::join!(
                candidate.challenge(there, [1; 32]),
                tokio::time::timeout(Duration::from_secs(2), echo)
            );
            replies.unwrap();
            assert_eq!(answer.unwrap_err().kind(), io::ErrorKind::TimedOut);
            let mut buf = [0; 33];
            assert_eq!(
                remote.try_recv_from(&mut buf).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        });
    }
}
