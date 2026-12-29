//! Fetch only when the profile needs a route. The network task never gets a
//! profile path, invitation, friend identifier, or the profile's storage key.
use super::{
    Worker,
    network::Job,
    routing::{
        self,
        roster::{List, MAX_BYTES},
    },
};
use crate::link::{Bond, CodeProblem, Problem, RelayStatus, Tell, Ticket};
use std::net::{SocketAddr, SocketAddrV4, ToSocketAddrs};
use std::pin::Pin;
use std::time::{Duration, Instant};
use tokio::{sync::Semaphore, time::timeout};

// Minimum (authorization generation, list revision) for new profiles in this build.
const MINIMUM: (u64, u64) = (1, 1);
const ROOT_BYTES: usize = 32;
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const RETRY_DELAY: Duration = Duration::from_secs(5);
const FAILURE_BACKOFF: Duration = Duration::from_secs(15 * 60);

type Download = Pin<Box<dyn Future<Output = routing::Res<Vec<u8>>> + Send>>;

#[derive(Clone, Copy)]
pub(super) struct Source {
    pub(super) root: [u8; 32],
    pub(super) download: fn() -> Download,
}

mod https;

pub(super) fn source() -> Option<Source> {
    let root = include_str!("../../../relay/operator/recovery.pub").trim_end();
    Some(Source {
        root: routing::roster::hex(root)?,
        download: https::download,
    })
}

pub(super) struct Refresh {
    source: Option<Source>,
    cached: Option<List>,
    pending: Option<Job<Update>>,
    next_check: Instant,
    retry: Instant,
    failure_delay: Duration,
    status: RelayStatus,
    pub(super) create: bool,
    pub(super) join: Option<(Ticket, String)>,
}

struct Update {
    bytes: Option<Vec<u8>>,
    list: List,
    seeds: Vec<SocketAddrV4>,
}

impl Refresh {
    pub(super) fn new(source: Option<Source>) -> Self {
        Self {
            source,
            cached: None,
            pending: None,
            next_check: Instant::now(),
            retry: Instant::now(),
            failure_delay: RETRY_DELAY,
            status: RelayStatus::Unavailable,
            create: false,
            join: None,
        }
    }

    #[cfg(test)]
    pub(super) fn elapse(&mut self, time: Duration) {
        self.retry -= time;
        self.next_check -= time;
    }

    pub(super) fn checking(&self) -> bool {
        self.pending.is_some()
    }
}

// Use the system resolver so VPN and per-domain DNS settings apply. A
// resolver call can outlive cancellation, so it holds the permit until exit.
async fn bootstrap() -> Vec<SocketAddrV4> {
    const HOSTS: [&str; 4] = [
        "router.bittorrent.com:6881",
        "dht.transmissionbt.com:6881",
        "dht.libtorrent.org:25401",
        "relay.pkarr.org:6881",
    ];
    static LOOKUPS: [Semaphore; HOSTS.len()] = [const { Semaphore::const_new(1) }; HOSTS.len()];
    let mut tasks = tokio::task::JoinSet::new();
    for (host, limit) in HOSTS.into_iter().zip(&LOOKUPS) {
        let Ok(slot) = limit.try_acquire() else {
            continue;
        };
        tasks.spawn_blocking(move || {
            let _slot = slot;
            host.to_socket_addrs().ok()?.find_map(|addr| match addr {
                SocketAddr::V4(v) if damson_relay::is_public_ipv4(*v.ip()) => Some(v),
                _ => None,
            })
        });
    }
    resolved(tasks, Duration::from_secs(8)).await
}

async fn resolved(
    mut tasks: tokio::task::JoinSet<Option<SocketAddrV4>>,
    limit: Duration,
) -> Vec<SocketAddrV4> {
    // One stalled resolver must not discard the other bootstrap addresses.
    let mut seeds = Vec::new();
    let _ = timeout(limit, async {
        while let Some(answer) = tasks.join_next().await {
            if let Ok(Some(addr)) = answer
                && !seeds.contains(&addr)
            {
                seeds.push(addr);
            }
        }
    })
    .await;
    seeds
}

fn select(
    public: [u8; 32],
    cached: Option<Vec<u8>>,
    fetched: routing::Res<Vec<u8>>,
) -> routing::Res<Update> {
    let old = match cached {
        Some(bytes) => Some(List::verify(&bytes, &public).ok_or("damaged relay cache")?)
            .filter(|list| list.version() >= MINIMUM),
        None => None,
    };
    let latest = fetched.ok().and_then(|bytes| {
        let list = List::verify(&bytes, &public).filter(|list| list.version() >= MINIMUM)?;
        old.as_ref()
            .is_none_or(|prior| list.follows(prior))
            .then_some((bytes, list))
    });
    let (bytes, list) = match latest {
        Some((bytes, list)) => (Some(bytes), list),
        None => (None, old.ok_or("no verified relay list")?),
    };
    Ok(Update {
        bytes,
        list,
        seeds: Vec::new(),
    })
}

impl Worker<'_> {
    fn needs_routes(&self) -> bool {
        self.talks
            .iter()
            .zip(self.profile.friends())
            .any(|(t, f)| t.session.is_none() && f.bond == Some(Bond::Friend))
    }

    fn relay_status(&mut self, status: RelayStatus) {
        if let Some(state) = self.registry.as_mut() {
            state.status = status;
            self.out.emit(Tell::Relays(status));
        }
    }

    pub(super) fn refresh_relays(&mut self, manual: bool) {
        self.refresh_with(manual, bootstrap);
    }

    pub(super) fn refresh_with<F>(&mut self, manual: bool, resolve: fn() -> F)
    where
        F: Future<Output = Vec<SocketAddrV4>> + Send + 'static,
    {
        if !manual && !self.needs_routes() {
            return;
        }
        let Some(state) = self.registry.as_mut() else {
            if manual {
                self.out.emit(Tell::Relays(if self.routes.is_some() {
                    RelayStatus::Ready
                } else {
                    RelayStatus::Unavailable
                }));
            }
            return;
        };
        let now = Instant::now();
        if !self.online
            || state.checking()
            || now < state.retry
            || (!manual && now < state.next_check)
        {
            if manual {
                self.out.emit(Tell::Relays(state.status));
            }
            return;
        }
        state.retry = now + RETRY_DELAY;
        state.next_check = now + FAILURE_BACKOFF;
        let Some(source) = state.source else {
            self.relay_status(RelayStatus::Unavailable);
            return;
        };
        // The encrypted record authenticates its trust anchor. Only a build
        // with a different recovery key can discard the prior checkpoint.
        let cache = match self.profile.relay_list(MAX_BYTES + ROOT_BYTES) {
            Ok(Some(raw)) if raw.starts_with(&source.root) => Some(raw[ROOT_BYTES..].to_vec()),
            Ok(Some(raw)) if raw.len() > ROOT_BYTES && state.cached.is_none() => None,
            Ok(None) if state.cached.is_none() => None,
            _ => {
                self.relay_status(RelayStatus::Unavailable);
                return;
            }
        };
        state.status = RelayStatus::Checking;
        self.out.emit(Tell::Relays(state.status));
        state.pending = Some(Job::spawn(async move {
            let fetched = timeout(Duration::from_secs(12), (source.download)())
                .await
                .unwrap_or(Err("timeout"));
            let mut selected = select(source.root, cache, fetched)?;
            if selected.list.operators().len() >= 2 {
                selected.seeds = resolve().await;
            }
            Ok(selected)
        }));
    }

    pub(super) fn stop_refresh(&mut self) {
        let Some(state) = self.registry.as_mut() else {
            return;
        };
        state.next_check = Instant::now();
        if state.pending.take().is_some() {
            state.status = if self.routes.is_some() {
                RelayStatus::Ready
            } else {
                RelayStatus::Unavailable
            };
            self.out.emit(Tell::Relays(state.status));
        }
        if let Some((ticket, _)) = state.join.take() {
            self.out.emit(Tell::Joined {
                ticket,
                result: Err(CodeProblem::Stopped),
            });
        }
    }

    pub(super) fn poll_relays(&mut self) {
        let Some(state) = self.registry.as_mut() else {
            return;
        };
        let Some(result) = state.pending.as_mut().and_then(Job::poll) else {
            if !state.checking() && Instant::now() >= state.next_check {
                self.refresh_relays(false);
            }
            return;
        };
        state.pending = None;
        let create = std::mem::take(&mut state.create);
        let join = state.join.take();
        let status = match result {
            Ok(update) => self.install_relays(update),
            Err(_) if self.routes.is_some() => RelayStatus::Ready,
            Err(_) => RelayStatus::Unavailable,
        };
        if let Some(state) = self.registry.as_mut() {
            if status == RelayStatus::Unavailable && self.routes.is_none() {
                // A saved friend may need a route before Wi-Fi has finished connecting.
                state.next_check = Instant::now() + state.failure_delay;
                state.failure_delay = (state.failure_delay * 2).min(FAILURE_BACKOFF);
            } else {
                state.failure_delay = RETRY_DELAY;
            }
        }
        self.relay_status(status);
        if create {
            if status == RelayStatus::Ready {
                self.invite();
            } else {
                self.out.emit(Tell::NoInvitation(Problem::NotConnected));
            }
        }
        if let Some((ticket, code)) = join {
            if status == RelayStatus::Ready {
                self.join_attempt(ticket, code, false);
            } else {
                self.out.emit(Tell::Joined {
                    ticket,
                    result: Err(CodeProblem::NotConnected),
                });
            }
        }
    }

    pub(super) fn registration_failed(&mut self) {
        if let Some(state) = self.registry.as_mut()
            && !state.checking()
        {
            state.retry = Instant::now();
            self.relay_status(RelayStatus::Unreachable);
        }
    }

    fn install_relays(&mut self, update: Update) -> RelayStatus {
        let Some(state) = self.registry.as_mut() else {
            return RelayStatus::Unavailable;
        };
        let Some(source) = state.source else {
            return RelayStatus::Unavailable;
        };
        let Update { bytes, list, seeds } = update;
        if state.cached.as_ref().is_some_and(|old| !list.follows(old)) {
            return RelayStatus::Unavailable;
        }
        // An authorization rollover or a new revision with identical operator
        // addresses must not end active calls or reset connection budgets.
        let operators = list.operators();
        let unchanged = state
            .cached
            .as_ref()
            .is_some_and(|old| old.operators() == operators);
        let fresh = bytes.is_some();
        if let Some(raw) = bytes
            && state.cached.as_ref() != Some(&list)
            && self
                .profile
                .store_relay_list(&[source.root.as_slice(), raw.as_slice()].concat())
                .is_err()
        {
            return RelayStatus::Unavailable;
        }
        state.cached = Some(list);
        if let Some(routes) = &mut self.routes
            && (unchanged || routes.expand(&operators).is_ok())
        {
            state.next_check = Instant::now()
                + if fresh {
                    CHECK_INTERVAL
                } else {
                    FAILURE_BACKOFF
                };
            return RelayStatus::Ready;
        }
        let mut status = if operators.len() < 2 {
            if fresh {
                RelayStatus::Empty
            } else {
                RelayStatus::Unavailable
            }
        } else {
            RelayStatus::Ready
        };
        let mut replacement = None;
        if status == RelayStatus::Ready {
            match routing::Links::approved(operators, seeds) {
                Ok(links) => {
                    if fresh {
                        state.next_check = Instant::now() + CHECK_INTERVAL;
                    }
                    replacement = Some(routing::Routes::new(links));
                }
                Err(_) => status = RelayStatus::Unavailable,
            }
        }
        if self.routes.is_some() {
            self.offline_pairing();
            self.end_retries();
            if let Some(previous) = self.routes.take() {
                tokio::spawn(async move {
                    let _ = previous.links.close().await;
                });
            }
        }
        self.routes = replacement;
        for talk in &mut self.talks {
            if talk.session.is_none() {
                talk.retry_now();
            }
        }
        self.chats();
        self.incomplete(None);
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::routing::roster::tests::document;
    use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};

    #[test]
    fn one_stalled_lookup_preserves_independent_bootstrap_results() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut tasks = tokio::task::JoinSet::new();
            let addr = SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 6881);
            tasks.spawn(std::future::pending());
            tasks.spawn(async move { Some(addr) });
            tasks.spawn(async move { Some(addr) });
            tasks.spawn(async { None });
            assert_eq!(resolved(tasks, Duration::from_millis(100)).await, [addr]);
        });
    }

    #[test]
    fn published_list_matches_the_approved_signer_and_operator_file() {
        let source = source().unwrap();
        let signed = include_bytes!("../../../docs/relays-v1.txt");
        let list = List::verify(signed, &source.root).unwrap();
        assert!(list.version() >= MINIMUM);
        let mut lines = signed.splitn(4, |&b| b == b'\n');
        let authorization = lines.next().unwrap();
        let _signature = lines.next().unwrap();
        let signer = lines.next().unwrap();
        assert_eq!(
            [authorization, b"\n", signer, b"\n"].concat(),
            include_bytes!("../../../relay/operator/signer.txt")
        );
        assert_eq!(
            lines.next().unwrap(),
            include_bytes!("../../../relay/operator/operators.txt")
        );
    }

    #[test]
    fn only_a_verified_monotonic_list_can_replace_the_cache() {
        let root = Ed25519KeyPair::generate().unwrap();
        let other = Ed25519KeyPair::generate().unwrap();
        let key = root.public_key().as_ref().try_into().unwrap();
        let active = "7 west.example.org\n8 east.example.org\n";
        let latest = document(&root, &format!("damson-relays-v1 9\n{active}"));
        let old = document(&root, "damson-relays-v1 8\n");
        let retired = document(&root, "damson-relays-v1 10\n7 -\n8 -\n");
        let forged = document(&other, "damson-relays-v1 11\n7 -\n8 -\n");
        assert!(select(key, None, Ok(forged.clone())).is_err());
        assert!(select(key, Some(forged.clone()), Ok(old.clone())).is_err());
        assert!(select(key, None, Err("offline")).is_err());
        for delivery in [Err("offline"), Ok(forged), Ok(old.clone())] {
            let update = select(key, Some(latest.clone()), delivery).unwrap();
            assert!(update.bytes.is_none());
            assert_eq!(update.list.revision, 9);
            assert_eq!(update.list.operators().len(), 2);
        }
        let first = select(key, Some(old), Ok(latest.clone())).unwrap();
        assert_eq!(first.bytes.as_ref(), Some(&latest));
        let next = select(key, first.bytes, Ok(retired.clone())).unwrap();
        assert_eq!(next.bytes, Some(retired));
        assert!(next.list.operators().is_empty());
        let rollback = select(key, next.bytes, Ok(latest)).unwrap();
        assert!(rollback.bytes.is_none() && rollback.list.operators().is_empty());
    }
}
