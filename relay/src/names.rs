//! Resolve relay names through the operating system.
//!
//! Reading nameserver addresses directly can skip per-domain VPN rules.
//! Delegate address selection and DNS policy to the system resolver.

use iroh::dns::{BoxIter, DnsError, DnsResolver, Resolver, TxtRecordData};
use std::{
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs},
    pin::Pin,
    sync::Arc,
};
use tokio::sync::Semaphore;

/// A system lookup cannot be canceled and can outlive its caller's timeout.
/// The permit stays with the blocking thread until the lookup returns.
const MAX_LOOKUPS: usize = 32;

type Lookup<T> = Pin<Box<dyn Future<Output = Result<T, DnsError>> + Send>>;

#[derive(Clone, Debug)]
struct System(Arc<Semaphore>);

pub(super) fn resolver() -> DnsResolver {
    DnsResolver::custom(System(Arc::new(Semaphore::new(MAX_LOOKUPS))))
}

impl System {
    fn lookup<T: Send + 'static>(
        &self,
        host: String,
        pick: fn(IpAddr) -> Option<T>,
    ) -> Lookup<BoxIter<T>> {
        let slots = self.0.clone();
        Box::pin(async move {
            let find = async {
                let slot = slots.acquire_owned().await.map_err(io::Error::other)?;
                tokio::task::spawn_blocking(move || {
                    let _slot = slot;
                    (host.as_str(), 0).to_socket_addrs()
                })
                .await?
            };
            let found: io::Result<_> = find.await;
            let list = found.map_err(|_| DnsError::NoResponse {
                meta: Default::default(),
            })?;
            Ok(Box::new(list.filter_map(move |a| pick(a.ip()))) as BoxIter<T>)
        })
    }
}

impl Resolver for System {
    fn lookup_ipv4(&self, host: String) -> Lookup<BoxIter<Ipv4Addr>> {
        self.lookup(host, |ip| match ip {
            IpAddr::V4(ip) if super::is_public_ipv4(ip) => Some(ip),
            _ => None,
        })
    }
    fn lookup_ipv6(&self, _: String) -> Lookup<BoxIter<Ipv6Addr>> {
        // Relay connections and direct address validation share the IPv4 policy.
        Box::pin(async { Ok(Box::new(std::iter::empty()) as BoxIter<Ipv6Addr>) })
    }
    /// Only Iroh's address lookup reads TXT records, and it is disabled.
    fn lookup_txt(&self, _: String) -> Lookup<BoxIter<TxtRecordData>> {
        Box::pin(async {
            Err(DnsError::NoResponse {
                meta: Default::default(),
            })
        })
    }
    fn clear_cache(&self) {}
    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(self.clone())
    }
}

// Keep the observation and the route checks on the same operator address.
// The hostname still identifies the TLS server.
#[derive(Clone)]
struct Fixed(String, Ipv4Addr);

impl std::fmt::Debug for Fixed {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("relay observation resolver")
    }
}

pub(super) fn fixed(host: &str, ip: Ipv4Addr) -> DnsResolver {
    DnsResolver::custom(Fixed(host.to_owned(), ip))
}

impl Resolver for Fixed {
    fn lookup_ipv4(&self, host: String) -> Lookup<BoxIter<Ipv4Addr>> {
        let ip = host
            .trim_end_matches('.')
            .eq_ignore_ascii_case(self.0.trim_end_matches('.'))
            .then_some(self.1);
        Box::pin(async move { Ok(Box::new(ip.into_iter()) as BoxIter<Ipv4Addr>) })
    }
    fn lookup_ipv6(&self, _: String) -> Lookup<BoxIter<Ipv6Addr>> {
        Box::pin(async { Ok(Box::new(std::iter::empty()) as BoxIter<Ipv6Addr>) })
    }
    fn lookup_txt(&self, _: String) -> Lookup<BoxIter<TxtRecordData>> {
        Box::pin(async {
            Err(DnsError::NoResponse {
                meta: Default::default(),
            })
        })
    }
    fn clear_cache(&self) {}
    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn block_on<T>(work: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(work)
    }

    #[test]
    fn system_resolution_excludes_nonpublic_relay_addresses() {
        block_on(async {
            let names = resolver();
            let limit = Duration::from_secs(3);
            let list: Vec<_> = names
                .lookup_ipv4("localhost", limit)
                .await
                .unwrap()
                .collect();
            assert!(list.is_empty());
            assert!(
                names
                    .lookup_ipv6("localhost", limit)
                    .await
                    .unwrap()
                    .next()
                    .is_none()
            );
            assert!(names.lookup_txt("localhost", limit).await.is_err());
        });
    }

    #[test]
    fn waiting_lookups_hold_no_thread() {
        block_on(async {
            let system = System(Arc::new(Semaphore::new(1)));
            let busy = system.0.clone().acquire_owned().await.unwrap();
            let names = DnsResolver::custom(system.clone());
            let limit = Duration::from_millis(50);
            assert!(names.lookup_ipv4("localhost", limit).await.is_err());
            drop(busy);
            assert!(names.lookup_ipv4("localhost", limit * 60).await.is_ok());
            assert_eq!(system.0.available_permits(), 1);
        });
    }
}
