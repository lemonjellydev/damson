//! Restore the relay path of a direct session after an operator outage.
//!
//! Iroh closes a relay path after 30 seconds without an answer and adds one
//! only to a new connection. It then opens the path chosen by our selector on
//! every connection to the same peer. A short connection without streams
//! therefore brings the relay back to the session, which keeps its keys,
//! stream and direct path throughout.
//!
//! Wait for Iroh to report a connected relay. With jitter, retries can be
//! nearly 32 seconds apart. Queuing a packet during that wait inflates the
//! measured round trip and can delay shutdown by a minute.

use super::endpoint::{Managed, destination};
use iroh::endpoint::{Connection, Incoming, RelayStatus, WeakConnectionHandle};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayConfig, Watcher};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};

/// Offered only between the two endpoints of an authenticated direct session.
pub(super) const ALPN: &[u8] = b"damson-relay-path/1";

const HANDSHAKE: Duration = Duration::from_secs(3);
const OPEN: Duration = Duration::from_secs(4);
const CHECK: Duration = Duration::from_secs(4);

// Two checks without a packet exceed the connection ping interval and leave
// time for an answer before the direct path's idle timeout.
const DIRECT_CHECK: Duration = Duration::from_millis(550);
const ANSWER_PAUSE: Duration = Duration::from_secs(1);

/// The session is direct and has no relay path to fall back on.
pub(super) fn missing(session: &Connection) -> bool {
    let paths = session.paths();
    !paths.is_empty() && !paths.iter().any(|p| p.is_relay())
}

fn needed(session: &WeakConnectionHandle) -> bool {
    session.upgrade().is_some_and(|c| missing(&c))
}

impl Managed {
    #[cfg(test)]
    pub(super) async fn request_backup(&self, session: &Connection, url: &iroh::RelayUrl) -> bool {
        let path = self.path().unwrap();
        let to = destination(url, path.peer, Some(path));
        request(&self.endpoint(), to, &session.weak_handle()).await
    }

    /// Run until the session closes. Hold no strong reference to it, so this
    /// task cannot delay its end or keep the endpoint's slot.
    pub(super) fn keep_backup(
        &self,
        session: &Connection,
        relay: Arc<RelayConfig>,
        requests: mpsc::Receiver<Incoming>,
    ) {
        let Some(path) = self.path() else { return };
        let peer = path.peer;
        let ep = self.endpoint();
        let client = session.side().is_client();
        let session = session.weak_handle();
        // Only the client can add a path to the session.
        let to = client.then(|| {
            let _ = path.direct.session.set(session.clone());
            destination(&relay.url, peer, Some(path))
        });
        // Contacts that share an operator lose it together. Spread the retries.
        let offset = Duration::from_millis(u64::from(self.id()[0]) * 16);
        self.runtime().spawn(async move {
            let serve = async {
                if to.is_none() {
                    answer(requests, peer).await;
                } else {
                    drop(requests);
                    std::future::pending().await
                }
            };
            let restore = async {
                sleep(offset).await;
                restore(&ep, &relay, to.as_ref(), &session).await;
            };
            tokio::select! {
                _ = session.closed() => {}
                () = serve => {}
                () = keep_direct(&session) => {}
                () = restore => {}
            }
        });
    }
}

// Both sides register with the operator again. Iroh dials an operator in its
// map until it answers and then keeps that connection open.
async fn restore(
    ep: &Endpoint,
    relay: &Arc<RelayConfig>,
    to: Option<&EndpointAddr>,
    session: &WeakConnectionHandle,
) {
    let mut status = ep.home_relay_status();
    loop {
        sleep(CHECK).await;
        if !needed(session) {
            continue;
        }
        ep.insert_relay(relay.url.clone(), relay.clone()).await;
        while needed(session) {
            if let Some(to) = to
                && status.get().iter().any(RelayStatus::is_connected)
            {
                request(ep, to.clone(), session).await;
            }
            sleep(CHECK).await;
        }
        ep.remove_relay(&relay.url).await;
    }
}

// Acknowledgments of relay traffic use the direct path. Each one postpones
// the next ping there without renewing the idle timeout, so late relay
// packets can close a working direct path. A datagram requires an answer on
// the selected path. Send one only after more than one missed ping.
async fn keep_direct(session: &WeakConnectionHandle) {
    let mut last = None;
    let mut quiet = 0;
    loop {
        sleep(DIRECT_CHECK).await;
        let Some(c) = session.upgrade() else {
            continue;
        };
        let received = c
            .paths()
            .iter()
            .find(|p| p.is_selected() && !p.is_relay())
            .map(|p| p.stats().udp_rx.datagrams);
        quiet = if received == last { quiet + 1 } else { 0 };
        last = received;
        if received.is_some() && quiet >= 2 {
            let _ = c.send_datagram(Default::default());
        }
    }
}

/// Return whether the peer accepted the connection.
pub(super) async fn request(
    ep: &Endpoint,
    to: EndpointAddr,
    session: &WeakConnectionHandle,
) -> bool {
    let Ok(Ok(c)) = timeout(HANDSHAKE, ep.connect(to, ALPN)).await else {
        return false;
    };
    let _ = timeout(OPEN, async {
        while needed(session) {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    c.close(0u32.into(), b"");
    true
}

// Serve one request at a time and accept no data on it. Anyone who learns the
// endpoint ID can ask, so pause between requests to bound the handshakes.
async fn answer(mut requests: mpsc::Receiver<Incoming>, peer: EndpointId) {
    while let Some(next) = requests.recv().await {
        let Ok(next) = next.accept() else { continue };
        if let Ok(Ok(c)) = timeout(HANDSHAKE, next).await {
            c.set_max_concurrent_bi_streams(0u32.into());
            if c.remote_id() == peer && c.alpn() == ALPN {
                let _ = timeout(HANDSHAKE + OPEN, c.closed()).await;
            }
            c.close(0u32.into(), b"");
        }
        sleep(ANSWER_PAUSE).await;
    }
}
