//! Synchronous adapter for Damson's TLS worker.

use super::{endpoint::Managed, expired, reset, stopped};
use damson_transport::{RelayStream, pairing::RelayRoute};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use std::io;
use std::sync::{Arc, atomic::Ordering::SeqCst};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tokio::{runtime::Handle, time::timeout};

/// One ordered stream. Call `RelayStream` methods on a blocking worker
/// while the connector runtime continues to drive the network.
pub struct Tunnel {
    owner: Managed,
    handle: Handle,
    route: RelayRoute,
    connection: Connection,
    tx: Option<SendStream>,
    rx: Option<RecvStream>,
    saved: std::collections::VecDeque<u8>,
    probe: Option<[u8; 32]>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    eof: bool,
}
fn bounded<T>(
    handle: &Handle,
    until: Instant,
    op: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    if Instant::now() >= until {
        return Err(expired());
    }
    // Polling an invitation can synchronously write its acceptance frame.
    // Yield this runtime worker before driving the write to its deadline.
    if Handle::try_current().is_ok_and(|rt| {
        !matches!(
            rt.runtime_flavor(),
            tokio::runtime::RuntimeFlavor::MultiThread
        )
    }) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    tokio::task::block_in_place(|| {
        handle.block_on(async move {
            tokio::time::timeout_at(until.into(), op)
                .await
                .map_err(|_| expired())?
        })
    })
}
impl Tunnel {
    #[cfg(test)]
    pub(super) async fn request_backup(&self, url: &iroh::RelayUrl) -> bool {
        self.owner.request_backup(&self.connection, url).await
    }
    pub(super) fn keep_backup(
        &self,
        relay: Arc<iroh::RelayConfig>,
        requests: tokio::sync::mpsc::Receiver<iroh::endpoint::Incoming>,
    ) {
        self.owner.keep_backup(&self.connection, relay, requests);
    }
    // The relay can win the initial race. Retain the original session unless
    // this connection can send directly and already has a relay for recovery.
    pub(super) async fn wait_for_paths(&self) -> io::Result<()> {
        let path = self.owner.path().ok_or_else(super::denied)?;
        let direct = iroh::TransportAddr::Custom(path.direct.peer.clone());
        timeout(Duration::from_millis(650), async {
            loop {
                self.check(Ok(()))?;
                if self.connection.close_reason().is_some() {
                    return Err(reset());
                }
                let ready = {
                    let paths = self.connection.paths();
                    paths.iter().any(|p| p.is_relay())
                        && paths
                            .iter()
                            .any(|p| p.is_selected() && p.remote_addr() == &direct)
                };
                if ready {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| expired())?
    }
    fn check<T>(&self, r: io::Result<T>) -> io::Result<T> {
        if self.cancelled.load(SeqCst) {
            Err(stopped())
        } else {
            r
        }
    }
    pub(super) fn new(
        owner: Managed,
        route: RelayRoute,
        connection: Connection,
        tx: SendStream,
        rx: RecvStream,
        probe: Option<[u8; 32]>,
    ) -> Self {
        Self {
            handle: owner.runtime(),
            owner,
            route,
            connection,
            tx: Some(tx),
            rx: Some(rx),
            saved: std::collections::VecDeque::new(),
            probe,
            cancelled: Arc::default(),
            eof: false,
        }
    }
}
impl RelayStream for Tunnel {
    fn route(&self) -> RelayRoute {
        self.route
    }
    fn interrupt(&self) -> Box<dyn FnOnce() + Send> {
        let c = self.connection.clone();
        let path = self.owner.path().map(|p| p.direct.clone());
        let cancelled = self.cancelled.clone();
        Box::new(move || {
            cancelled.store(true, SeqCst);
            if let Some(p) = path {
                p.revoke();
            }
            c.close(0u32.into(), b"")
        })
    }
    fn read_until(&mut self, data: &mut [u8], deadline: Instant) -> io::Result<usize> {
        self.check(Ok(()))?;
        if Instant::now() >= deadline {
            return Err(expired());
        }
        // An accepted route becomes reachable only when a worker has
        // admitted the stream and started reading its handshake.
        if let Some(reply) = self.probe.take() {
            let mut rest = &reply[..];
            while !rest.is_empty() {
                let n = self.write_until(rest, deadline)?;
                if n == 0 {
                    return Err(stopped());
                }
                rest = &rest[n..];
            }
        }
        if data.is_empty() || self.eof {
            return Ok(0);
        }
        if !self.saved.is_empty() {
            let read = std::io::Read::read(&mut self.saved, data);
            return self.check(read);
        }
        let result = bounded(&self.handle, deadline, async {
            self.rx
                .as_mut()
                .ok_or_else(stopped)?
                .read(data)
                .await
                .map(|n| n.unwrap_or(0))
                .map_err(|_| reset())
        });
        if matches!(result, Ok(0)) {
            self.eof = true;
        }
        self.check(result)
    }
    fn write_until(&mut self, data: &[u8], deadline: Instant) -> io::Result<usize> {
        self.check(Ok(()))?;
        if self.probe.is_some() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let tx = self.tx.as_mut().ok_or_else(stopped)?;
        let result = bounded(&self.handle, deadline, async {
            tx.write(data).await.map_err(|_| reset())
        });
        self.check(result)
    }
    fn readable(&mut self, deadline: Option<Instant>) -> io::Result<bool> {
        self.check(Ok(()))?;
        if !self.saved.is_empty() || self.eof {
            return self.check(Ok(true));
        }
        // A readiness poll may be the only chance to get ciphertext until the next turn.
        // Pull at most one application chunk and retain every byte for rustls.
        let mut b = [0; damson_core::file::CHUNK_BYTES];
        let next = if let Some(limit) = deadline {
            match self.read_until(&mut b, limit) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::TimedOut => return Ok(false),
                Err(e) => return Err(e),
            }
        } else {
            let _runtime = self.handle.enter();
            let polled = {
                let mut op = std::pin::pin!(self.rx.as_mut().ok_or_else(stopped)?.read(&mut b));
                op.as_mut().poll(&mut Context::from_waker(Waker::noop()))
            };
            match polled {
                Poll::Pending => return self.check(Ok(false)),
                Poll::Ready(r) => self.check(r.map_err(|_| reset()))?.unwrap_or(0),
            }
        };
        if next == 0 {
            self.eof = true;
        }
        self.saved.extend(&b[..next]);
        self.check(Ok(true))
    }
}
impl Drop for Tunnel {
    fn drop(&mut self) {
        if self.cancelled.load(SeqCst) {
            return;
        }
        let Some(mut tx) = self.tx.take() else { return };
        let Some(mut rx) = self.rx.take() else { return };
        let eof_seen = self.eof;
        let ep = self.owner.clone();
        let c = self.connection.clone();
        self.handle.spawn(async move {
            let _guard = ep;
            if tx.finish().is_err() {
                return;
            }
            let drained = timeout(Duration::from_secs(2), async {
                let (sent, eof) = tokio::join!(tx.stopped(), async {
                    if eof_seen {
                        return true;
                    }
                    // Bound trailing ciphertext. Only Session can process receipts.
                    let mut data = [0u8; 4096];
                    let mut left = 262144;
                    loop {
                        match rx.read(&mut data).await {
                            Ok(None) => return true,
                            Ok(Some(n)) if n > 0 && n <= left => left -= n,
                            _ => return false,
                        }
                    }
                });
                matches!(sent, Ok(None)) && eof
            })
            .await;
            if matches!(drained, Ok(true)) {
                // QUIC can still have a delayed acknowledgment waiting for the peer FIN.
                let _ = timeout(Duration::from_millis(100), c.closed()).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::runtime::Builder;

    #[test]
    fn bounded_io_yields_the_runtime_worker_and_rejects_single_thread_reentry() {
        let rt = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let other = Builder::new_current_thread().enable_all().build().unwrap();
        let op = || {
            bounded(
                rt.handle(),
                Instant::now() + Duration::from_secs(1),
                async { Ok(7) },
            )
        };
        assert_eq!(op().unwrap(), 7);
        assert_eq!(rt.block_on(async { op() }).unwrap(), 7);
        assert_eq!(
            other.block_on(async { op() }).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
