//! Bind a single relay and retain its slot through final endpoint shutdown.

use super::{Pool, Tunnel, denied, reset, stopped};
use damson_transport::pairing::RelayRoute;
use iroh::Watcher;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl,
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

const ALPN: &[u8] = b"damson-relay/1";
const CLOSE_LIMIT: Duration = Duration::from_secs(6);
const WINDOW: u32 = 262144;

struct Only(RelayUrl, Option<EndpointId>);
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
        if self.1 == Some(to.id)
            && alpn == ALPN
            && to.addrs.len() == 1
            && to.relay_urls().any(|r| *r == self.0)
        {
            Action::Accept
        } else {
            Action::Reject
        }
    }
}

struct Guard {
    url: RelayUrl,
    ep: Endpoint,
    pool: Arc<Pool>,
    close: Option<(OwnedSemaphorePermit, JoinHandle<()>)>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let Some((permit, task)) = self.close.take() else {
            return;
        };
        let pool = self.pool.clone();
        let ep = self.ep.clone();
        self.pool.runtime.spawn(async move {
            let _slot = permit;
            let abort = task.abort_handle();
            let done = timeout(CLOSE_LIMIT, async {
                ep.close().await;
                task.await.is_ok() && ep.is_closed()
            })
            .await;
            if !matches!(done, Ok(true)) {
                abort.abort();
                pool.close_failed.store(true, Ordering::Release);
            }
        });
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

#[derive(Clone)]
pub(super) struct Managed(Arc<Guard>);

impl Pool {
    pub(super) async fn bind(
        self: &Arc<Self>,
        permit: OwnedSemaphorePermit,
        url: &RelayUrl,
        to: Option<EndpointId>,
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
            .send_window(WINDOW.into())
            .build();
        let ep = Endpoint::builder(presets::Minimal)
            .transport_config(quic)
            .net_report_config(config)
            // The builder starts without system nameservers. Keep public DNS fallback disabled.
            .dns_resolver(
                iroh::dns::DnsResolver::builder()
                    .with_system_defaults()
                    .disable_fallback()
                    .build(),
            )
            .clear_ip_transports()
            .clear_address_lookup()
            .alpns(if to.is_none() {
                vec![ALPN.to_vec()]
            } else {
                Vec::new()
            })
            .relay_mode(RelayMode::custom([url.clone()]))
            .hooks(Only(url.clone(), to))
            .bind()
            .await
            .map_err(|_| io::ErrorKind::AddrNotAvailable)?;
        let (tx, rx) = mpsc::channel(1);
        let task = self.runtime.spawn(serve(ep.clone(), tx));
        let owner = Managed(Arc::new(Guard {
            ep,
            pool: self.clone(),
            url: url.clone(),
            close: Some((permit, task)),
        }));
        owner.validate(url)?;
        Ok((owner, rx))
    }
}

fn relayed(c: &Connection) -> io::Result<()> {
    let paths = c.paths();
    if paths.iter().any(|p| p.is_ip()) || paths.iter().filter(|p| p.is_relay()).count() != 1 {
        return Err(denied());
    }
    Ok(())
}

impl Managed {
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

    pub(super) async fn accept(&self, incoming: Incoming, route: RelayRoute) -> io::Result<Tunnel> {
        if route.endpoint != self.id() {
            return Err(denied());
        }
        let c = incoming.await.map_err(|_| reset())?;
        relayed(&c)?;
        // The probe is the caller's first stream write. Once QUIC is up,
        // reserve time for a second caller if the first sends nothing.
        let (tx, rx, nonce) = timeout(Duration::from_secs(2), async {
            let (tx, mut rx) = c.accept_bi().await.map_err(|_| reset())?;
            let mut nonce = [0; 32];
            rx.read_exact(&mut nonce).await.map_err(|_| reset())?;
            Ok::<_, io::Error>((tx, rx, nonce))
        })
        .await
        .map_err(|_| super::expired())??;
        relayed(&c)?;
        Ok(Tunnel::new(self.clone(), route, c, tx, rx, Some(nonce)))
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
            .connect(EndpointAddr::new(id).with_relay_url(url.clone()), ALPN)
            .await
            .map_err(|_| reset())?;
        if c.remote_id() != id {
            return Err(denied());
        }
        self.validate(url)?;
        relayed(&c)?;
        let (mut tx, mut rx) = c.open_bi().await.map_err(|_| reset())?;
        // Only the route chosen after this echo starts contact authentication.
        let nonce = iroh::SecretKey::generate().public();
        tx.write_all(nonce.as_bytes()).await.map_err(|_| reset())?;
        let mut reply = [0; 32];
        rx.read_exact(&mut reply).await.map_err(|_| reset())?;
        if &reply != nonce.as_bytes() {
            return Err(denied());
        }
        relayed(&c)?;
        Ok(Tunnel::new(self.clone(), route, c, tx, rx, None))
    }
}
