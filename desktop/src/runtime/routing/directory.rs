//! A signed Mainline record carries one encrypted route advertisement.
//! A lookup never supplies a network address. The caller authenticates the
//! record, checks its lifetime and maps relay numbers to approved operators.

use futures_core::Stream;
use iroh::{EndpointId, SecretKey};
use n0_mainline::{Dht, Mode, MutableItem};
use std::future::poll_fn;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::pin::Pin;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const MAX_SEEDS: usize = 16;
const MAX_ANSWERS: usize = 64;
const MAX_BYTES: usize = 128;

/// Errors omit the lookup identity, addresses and record contents.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::runtime) enum Error {
    Configuration,
    Clock,
    Storage,
    /// The profile has no journal for this contact.
    Missing,
    /// The journal is incomplete or fails authentication.
    Damaged,
    NoNetwork,
    NotFound,
    Unavailable,
    Timeout,
    TooManyAnswers,
    Unapproved,
    InvalidRecord,
    Expired,
    FromFuture,
    Exhausted,
    Rollback,
    Conflict,
    /// An unsigned rejection cannot advance the local checkpoint.
    Superseded,
    Publication,
}

/// Last signed statement for a single discovery key. A missing signature
/// marks conflicting contents at this sequence until a newer record arrives.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct Checkpoint {
    pub sequence: i64,
    pub signature: Option<[u8; 64]>,
}

/// The profile owns these checkpoints. Give one worker exclusive access
/// to each key across the entire lookup or publication, including awaits.
/// Authenticate saved data. Distinguish read errors from a new key.
/// Run the directory on a dedicated worker with bounded journal operations.
/// Network deadlines do not include synchronous storage calls.
pub(super) trait Journal {
    type Error;
    fn load(&mut self, id: EndpointId) -> Result<Option<Checkpoint>, Self::Error>;
    /// Atomically compare the stored value with `expected` and commit the
    /// replacement durably. A mismatch or failed commit must return an error.
    fn save(
        &mut self,
        id: EndpointId,
        expected: Option<Checkpoint>,
        checkpoint: Checkpoint,
    ) -> Result<(), Self::Error>;
}

fn load(store: &mut impl Journal, id: EndpointId) -> Result<Option<Checkpoint>, Error> {
    let entry = store.load(id).map_err(|_| Error::Storage)?;
    if entry.is_some_and(|c| c.sequence == i64::MAX) {
        return Err(Error::Exhausted);
    }
    if entry.is_some_and(|c| c.sequence < 1) {
        return Err(Error::Storage);
    }
    Ok(entry)
}

/// Retain only the highest verified version. Mainline verifies incoming
/// signatures and targets. Never interpret a route before selection ends.
#[derive(Default)]
struct Answers {
    newest: Option<MutableItem>,
    conflict: bool,
    count: usize,
}

impl Answers {
    fn push(&mut self, id: EndpointId, item: MutableItem) -> Result<(), Error> {
        self.observe(id, item);
        self.count += 1;
        if self.count > MAX_ANSWERS {
            return Err(Error::TooManyAnswers);
        }
        Ok(())
    }

    fn observe(&mut self, id: EndpointId, item: MutableItem) {
        if item.key() != id.as_bytes() || item.salt().is_some() {
            return;
        }
        if let Some(old) = &self.newest {
            if item.seq() < old.seq() {
                return;
            }
            if item.seq() == old.seq() {
                self.conflict |= item.value() != old.value() || item.signature() != old.signature();
                return;
            }
        }
        self.newest = Some(item);
        self.conflict = false;
    }

    fn finish(
        self,
        id: EndpointId,
        store: &mut impl Journal,
        last: Option<Checkpoint>,
        outcome: Result<(), Error>,
    ) -> Result<MutableItem, Error> {
        let Some(item) = self.newest else {
            outcome?;
            return Err(Error::NotFound);
        };
        let sequence = item.seq();
        if sequence < 1 {
            return Err(Error::InvalidRecord);
        }
        let mut stamp = Checkpoint {
            sequence,
            signature: Some(*item.signature()),
        };
        if let Some(previous) = last {
            if previous.sequence > sequence {
                return Err(Error::Rollback);
            }
            if previous.sequence == sequence && previous.signature != stamp.signature {
                stamp.signature = None;
            }
        }
        if self.conflict {
            stamp.signature = None;
        }
        // Persist even an unreadable or disallowed update. Otherwise an old
        // approved destination could reappear on the next lookup.
        if last != Some(stamp) {
            store.save(id, last, stamp).map_err(|_| Error::Storage)?;
        }
        // Preserve the terminal sequence as a barrier to replay even though
        // this key has no usable successor.
        if sequence == i64::MAX {
            return Err(Error::Exhausted);
        }
        if stamp.signature.is_none() {
            return Err(Error::Conflict);
        }
        // A partial response may advance the checkpoint but cannot authorize a dial.
        outcome?;
        // Preserve the checkpoint even for malformed records. An older
        // advertisement must stay rejected after restart.
        if item.value().is_empty() || item.value().len() > MAX_BYTES {
            return Err(Error::InvalidRecord);
        }
        Ok(item)
    }
}

/// Bootstrap nodes can refer a client to additional Mainline peers.
/// The list controls startup and cannot confine all UDP traffic.
pub(super) fn validate_seeds(seeds: &[SocketAddrV4]) -> Result<(), Error> {
    if seeds.is_empty()
        || seeds.len() > MAX_SEEDS
        || seeds.iter().enumerate().any(|(i, a)| {
            a.port() == 0
                || a.ip().is_unspecified()
                || a.ip().is_multicast()
                || a.ip().is_broadcast()
                || seeds[..i].contains(a)
        })
    {
        return Err(Error::Configuration);
    }
    Ok(())
}

/// Mainline permits local referrals from local responders. Reject bootstrap
/// nodes on local and special-purpose networks, including deprecated 6to4.
/// Mainline applies its own address checks to subsequent referrals.
pub(super) fn is_public(ip: Ipv4Addr) -> bool {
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

/// One client, one UDP socket and no background publication. Upstream
/// diagnostics can include socket addresses. Keep network tracing disabled.
pub(super) struct Directory<J> {
    dht: Dht,
    store: J,
}

// A node may have stored the record even when every reply timed out.
// Keep the library deadline consistent with the outer publication deadline.
fn publication_error(error: n0_mainline::errors::PutMutableError) -> Error {
    use n0_mainline::errors::{PutMutableError, PutQueryError};
    match error {
        PutMutableError::Concurrency(_) => Error::Superseded,
        PutMutableError::Query(PutQueryError::Timeout) => Error::Timeout,
        PutMutableError::Query(_) => Error::Publication,
    }
}

pub(super) struct Client {
    dht: Dht,
}
impl Client {
    /// Start inside a Tokio runtime with networking and timers enabled.
    /// Only a trusted deployment can supply the bootstrap list.
    pub fn open(seeds: &[SocketAddrV4]) -> Result<Self, Error> {
        validate_seeds(seeds)?;
        tokio::runtime::Handle::try_current().map_err(|_| Error::Configuration)?;
        let dht = Dht::builder()
            .mode(Mode::Client)
            .bootstrap(seeds)
            .port(0)
            .build()
            .map_err(|_| Error::Unavailable)?;
        Ok(Self { dht })
    }
    pub fn attach<J: Journal>(&self, store: J) -> Directory<J> {
        Directory {
            dht: self.dht.clone(),
            store,
        }
    }
}
impl<J: Journal> Directory<J> {
    async fn collect(&self, id: EndpointId, answers: &mut Answers) -> Result<(), Error> {
        let mut stream = self
            .dht
            .get_mutable(id.as_bytes(), None, None)
            .await
            .map_err(|_| Error::Unavailable)?;
        while let Some(item) = poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await {
            answers.push(id, item)?;
        }
        if answers.newest.is_none() {
            let info = self.dht.info().await.map_err(|_| Error::Unavailable)?;
            if info.routing_table_size() == 0 {
                return Err(Error::NoNetwork);
            }
        }
        Ok(())
    }

    /// Reserve the sequence before transmission. A timeout does not tell
    /// the publisher whether a remote node retained the signed record.
    pub async fn post(
        &mut self,
        key: &SecretKey,
        body: impl FnOnce(i64) -> Result<Vec<u8>, Error>,
    ) -> Result<i64, Error> {
        let id = key.public();
        let last = load(&mut self.store, id)?;
        let seq = last.map_or(1, |c| c.sequence + 1);
        if seq == i64::MAX {
            return Err(Error::Exhausted);
        }
        let data = body(seq)?;
        if data.is_empty() || data.len() > MAX_BYTES {
            return Err(Error::InvalidRecord);
        }
        let item = MutableItem::new(key.as_signing_key(), &data, seq, None);
        self.store
            .save(
                id,
                last,
                Checkpoint {
                    sequence: seq,
                    signature: Some(*item.signature()),
                },
            )
            .map_err(|_| Error::Storage)?;
        tokio::time::timeout(TIMEOUT, self.dht.put_mutable(item, None))
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(publication_error)?;
        Ok(seq)
    }
    /// Return the highest signed record only after collecting all answers.
    pub async fn get(&mut self, id: EndpointId) -> Result<(i64, Vec<u8>), Error> {
        let last = load(&mut self.store, id)?;
        let mut answers = Answers::default();
        let outcome = tokio::time::timeout(TIMEOUT, self.collect(id, &mut answers))
            .await
            .map_err(|_| Error::Timeout)
            .and_then(|r| r);
        let winner = answers.finish(id, &mut self.store, last, outcome)?;
        Ok((winner.seq(), winner.value().to_vec()))
    }
}

#[cfg(test)]
mod tests;
