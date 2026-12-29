//! A lookup can locate a saved friend. Only the authenticated session can confirm delivery.
#[cfg(test)]
use super::IDS;
use super::directory::{Checkpoint, Client, Directory, Error, Journal};
use super::{Opened, RelayRoute};
use crate::link::ProfileProblem;
use crate::runtime::vault::{self, Secret};
use aws_lc_rs::aead::{AES_256_GCM_SIV, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::hkdf::{HKDF_SHA256, Salt};
use iroh::{EndpointId, SecretKey};
use std::net::SocketAddrV4;
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, Error>;
type Routes = [RelayRoute; 2];
const DOMAIN: &[u8] = b"damson-route/1";
const DAY: u64 = 86400;
const BODY: usize = 1 + 8 + 2 * 33;
const SEALED: usize = NONCE_LEN + BODY + 16;
const STAMP: usize = 8 + 32 + 8 + 1 + 64;
const BAD: Error = Error::InvalidRecord;

fn derive(
    root: &Secret,
    label: &[u8],
    publisher: &[u8],
    reader: &[u8],
    day: u64,
) -> Result<Secret> {
    let prk = Salt::new(HKDF_SHA256, DOMAIN).extract(&root[..]);
    let mut buffer = Secret::new([0; 32]);
    prk.expand(
        &[
            label,
            digest(&SHA256, publisher).as_ref(),
            digest(&SHA256, reader).as_ref(),
            &day.to_be_bytes(),
        ],
        HKDF_SHA256,
    )
    .map_err(|_| BAD)?
    .fill(&mut buffer[..])
    .map_err(|_| BAD)?;
    Ok(buffer)
}

const MAX_AGE: u64 = 300;
const MAX_SKEW: u64 = 30;

/// Hold the deadline that applied when this authenticated record was read.
/// A backward clock correction must never extend an existing permission.
#[derive(Clone, Copy)]
pub(crate) struct Validity {
    earliest: u64,
    ends: u64,
    until: std::time::Instant,
}
impl Validity {
    fn new(
        issued: u64,
        shift: u64,
        sampled: std::time::Instant,
        wall: std::time::Duration,
    ) -> Result<Self> {
        let start = (issued.checked_add(shift).ok_or(Error::Clock)? / DAY) * DAY;
        let earliest = issued
            .saturating_sub(MAX_SKEW)
            .max(start.saturating_sub(shift));
        let next_period = start
            .checked_add(DAY)
            .and_then(|n| n.checked_sub(shift))
            .ok_or(Error::Clock)?;
        let ends = issued
            .checked_add(MAX_AGE)
            .ok_or(Error::Clock)?
            .min(next_period);
        let remaining = std::time::Duration::from_secs(ends)
            .checked_sub(wall)
            .ok_or(Error::Expired)?;
        let until = sampled.checked_add(remaining).ok_or(Error::Clock)?;
        let window = Self {
            earliest,
            ends,
            until,
        };
        if !window.contains(sampled, wall) {
            return Err(Error::Expired);
        }
        Ok(window)
    }
    fn contains(self, at: std::time::Instant, wall: std::time::Duration) -> bool {
        (self.earliest..self.ends).contains(&wall.as_secs()) && at < self.until
    }
    /// Reserve a full additional window on both clocks. System sleep and
    /// a change of the daily lookup key can invalidate a live registration.
    pub(super) fn covers(self, extra: std::time::Duration) -> bool {
        let now = std::time::Instant::now();
        let Ok(wall) = clock() else { return false };
        self.covers_at(now, wall, extra)
    }

    fn covers_at(
        self,
        now: std::time::Instant,
        wall: std::time::Duration,
        extra: std::time::Duration,
    ) -> bool {
        let (Some(at), Some(end)) = (now.checked_add(extra), wall.checked_add(extra)) else {
            return false;
        };
        self.contains(now, wall) && self.contains(at, end)
    }

    pub(crate) fn check(self) -> super::Res<std::time::Instant> {
        let now = std::time::Instant::now();
        let wall = clock().map_err(|_| "clock")?;
        if self.contains(now, wall) {
            Ok(self.until)
        } else {
            Err("expired")
        }
    }
}

fn clock() -> Result<std::time::Duration> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| Error::Clock)
}

pub struct Current {
    signing: SecretKey,
    body: Secret,
    day: u64,
    shift: u64,
}

fn validated(pair: Routes, approved: &[u8]) -> Result<Routes> {
    if pair[0].number == pair[1].number || pair[0].endpoint == pair[1].endpoint {
        return Err(BAD);
    }
    for route in pair {
        if route.number == 0 || !approved.contains(&route.number) {
            return Err(Error::Unapproved);
        }
        if route.endpoint == [0; 32] || EndpointId::from_bytes(&route.endpoint).is_err() {
            return Err(BAD);
        }
    }
    Ok(pair)
}

impl Current {
    fn new(secret: &Secret, publisher: &[u8], reader: &[u8], now: u64) -> Result<Self> {
        if publisher.is_empty() || reader.is_empty() || publisher == reader || now == 0 {
            return Err(BAD);
        }
        let seed = derive(secret, b"offset", publisher, reader, 0)?;
        let shift = u64::from_be_bytes(seed[..8].try_into().unwrap()) % DAY;
        let day = now.checked_add(shift).ok_or(Error::Clock)? / DAY;
        let label = derive(secret, b"label", publisher, reader, day)?;
        Ok(Self {
            day,
            shift,
            signing: SecretKey::from_bytes(&label),
            body: derive(secret, b"body", publisher, reader, day)?,
        })
    }
    fn period(&self, t: u64) -> Result<u64> {
        Ok(t.checked_add(self.shift).ok_or(Error::Clock)? / DAY)
    }
    fn aad(&self, seq: i64) -> Result<Vec<u8>> {
        if seq < 1 || seq == i64::MAX {
            return Err(BAD);
        }
        Ok([
            DOMAIN,
            &self.day.to_be_bytes(),
            self.signing.public().as_bytes(),
            &seq.to_be_bytes(),
        ]
        .concat())
    }
    fn current_at(&self, now: u64) -> Result<bool> {
        if now == 0 {
            return Err(Error::Clock);
        }
        Ok(self.period(now)? == self.day)
    }

    fn encode(&self, seq: i64, pair: Routes, now: u64, approved: &[u8]) -> Result<Vec<u8>> {
        if !self.current_at(now)? {
            return Err(Error::Clock);
        }
        let pair = validated(pair, approved)?;
        let mut data = Zeroizing::new(Vec::with_capacity(BODY));
        data.push(1);
        data.extend_from_slice(&now.to_be_bytes());
        for r in pair {
            data.push(r.number);
            data.extend_from_slice(&r.endpoint);
        }
        self.encrypt(seq, &mut data)
    }
    fn encrypt(&self, seq: i64, data: &mut [u8]) -> Result<Vec<u8>> {
        let key = RandomizedNonceKey::new(&AES_256_GCM_SIV, &self.body[..]).map_err(|_| BAD)?;
        let (nonce, tag) = key
            .seal_in_place_separate_tag(Aad::from(self.aad(seq)?), data)
            .map_err(|_| BAD)?;
        Ok([&nonce.as_ref()[..], data, tag.as_ref()].concat())
    }
    #[cfg(test)]
    fn decode(&self, seq: i64, blob: &[u8], now: u64, approved: &[u8]) -> Result<Routes> {
        self.timed(seq, blob, now, approved)
            .map(|(routes, _)| routes)
    }
    fn timed(&self, seq: i64, blob: &[u8], now: u64, approved: &[u8]) -> Result<(Routes, u64)> {
        if blob.len() != SEALED {
            return Err(BAD);
        }
        let key = RandomizedNonceKey::new(&AES_256_GCM_SIV, &self.body[..]).map_err(|_| BAD)?;
        let nonce = Nonce::try_assume_unique_for_key(&blob[..NONCE_LEN]).map_err(|_| BAD)?;
        let mut scratch = Zeroizing::new(blob[NONCE_LEN..].to_vec());
        let data = key
            .open_in_place(nonce, Aad::from(self.aad(seq)?), &mut scratch)
            .map_err(|_| BAD)?;
        if data.len() != BODY || data[0] != 1 {
            return Err(BAD);
        }
        let issued = u64::from_be_bytes(data[1..9].try_into().unwrap());
        if issued == 0 || self.period(issued)? != self.day {
            return Err(BAD);
        }
        if now.saturating_sub(issued) >= MAX_AGE || self.period(now)? != self.day {
            return Err(Error::Expired);
        }
        if issued.saturating_sub(now) > MAX_SKEW {
            return Err(Error::FromFuture);
        }
        let at = |n: usize| RelayRoute {
            number: data[n],
            endpoint: data[n + 1..n + 33].try_into().unwrap(),
        };
        Ok((validated([at(9), at(42)], approved)?, issued))
    }
}

use crate::runtime::profile::Friend;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const SEND: &str = "send";
const READ: &str = "read";

// Every worker has its own lease. After a contact changes, a finishing job
// may no longer replace even the old checkpoint.
pub const MAX_PROOFS: usize = 4;
type Interrupt = Box<dyn FnOnce() + Send>;
#[derive(Default)]
struct Active {
    stopped: bool,
    proofs: [Option<Interrupt>; MAX_PROOFS],
}
#[derive(Clone, Default)]
pub struct Lease(Arc<Mutex<Active>>);
impl Lease {
    pub fn retire(&self) {
        let stops = {
            let mut active = self.0.lock().unwrap_or_else(|e| e.into_inner());
            active.stopped = true;
            std::mem::take(&mut active.proofs)
        };
        for close in stops.into_iter().flatten() {
            close();
        }
    }
    pub fn active(&self) -> bool {
        self.0.lock().is_ok_and(|active| !active.stopped)
    }

    // Unlike a temporary permit, an attachment lives until the entire
    // attempt is retired or handed to the profile worker. A late attachment
    // must close its resource even if cancellation has already drained the list.
    pub fn attach(&self, close: Interrupt) -> bool {
        if let Ok(mut active) = self.0.lock()
            && !active.stopped
            && let Some(slot) = active.proofs.iter_mut().find(|p| p.is_none())
        {
            *slot = Some(close);
            return true;
        }
        close();
        false
    }

    pub fn enter(&self, close: Interrupt) -> Option<Permit> {
        let mut active = self.0.lock().ok()?;
        if active.stopped {
            return None;
        }
        let slot = active.proofs.iter().position(Option::is_none)?;
        active.proofs[slot] = Some(close);
        Some(Permit(self.clone(), slot))
    }
}
pub struct Permit(Lease, usize);
impl Drop for Permit {
    fn drop(&mut self) {
        let Lease(ref shared) = self.0;
        shared.lock().unwrap_or_else(|e| e.into_inner()).proofs[self.1] = None;
    }
}

fn location(dir: &Path, own: &[u8], other: &[u8], secret: &Secret) -> Result<PathBuf> {
    if secret.iter().all(|b| *b == 0) || own == other || own.is_empty() || other.is_empty() {
        return Err(Error::Configuration);
    }
    let id = derive(secret, b"local-directory", own, other, 0)?;
    Ok(dir.join(format!("route-{}", vault::hex(&id[..]))))
}

fn absent(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

// Never overwrite an earlier pairing. The contact book is the only durable
// pointer to these two files. Prepare them before publishing the new book.
pub struct Prepared(Option<PathBuf>);
impl Prepared {
    fn create(dir: &Path, own: &[u8], other: &[u8], secret: &Secret, now: u64) -> Result<Self> {
        let path = location(dir, own, other, secret)?;
        vault::private_directory(&path, true).map_err(|_| Error::Storage)?;
        let prepared = Self(Some(path));
        for writing in [true, false] {
            let (_, ledger) = Ledger::new(dir, own, other, secret, writing, now, Lease::default())?;
            ledger.persist(None)?;
        }
        #[cfg(not(windows))]
        fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|_| Error::Storage)?;
        Ok(prepared)
    }
    pub fn begin(
        p: &Opened,
        contact: &damson_transport::pairing::Contact,
        now: u64,
    ) -> Result<Self> {
        let (_, _, route) = contact.contact_secrets();
        Self::create(
            p.directory(),
            p.identity.public_key(),
            contact.public_key(),
            &zeroize::Zeroizing::new(*route),
            now,
        )
    }
    pub fn keep(mut self) {
        self.0 = None;
    }
}
impl Drop for Prepared {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = discard(&path);
        }
    }
}
fn discard(path: &Path) -> Result<()> {
    vault::private_directory(path, false).map_err(|_| Error::Storage)?;
    for item in [SEND, READ] {
        match fs::remove_file(path.join(item)) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            _ => return Err(Error::Storage),
        }
    }
    fs::remove_dir(path).map_err(|_| Error::Storage)
}
pub fn retire(p: &Opened, f: &Friend) -> Result<()> {
    let path = location(p.directory(), p.identity.public_key(), &f.public, &f.route)?;
    if absent(&path) {
        return Ok(());
    }
    discard(&path)
}
// One file per direction held under the existing exclusive profile lock.
pub struct Ledger {
    key: Secret,
    name: &'static str,
    dir: PathBuf,
    lease: Lease,
    day: u64,
    expected: EndpointId,
}
impl Ledger {
    fn new(
        dir: &Path,
        own: &[u8],
        other: &[u8],
        secret: &Secret,
        writing: bool,
        now: u64,
        lease: Lease,
    ) -> Result<(Current, Self)> {
        let path = location(dir, own, other, secret)?;
        // An unreachable profile directory says nothing about its contents.
        if absent(&path) && vault::private_directory(dir, false).is_ok() {
            return Err(Error::Missing);
        }
        vault::private_directory(&path, false).map_err(|_| Error::Storage)?;
        let (from, to) = if writing { (own, other) } else { (other, own) };
        let current = Current::new(secret, from, to, now)?;
        let journal = Self {
            key: derive(
                secret,
                if writing {
                    b"local-write"
                } else {
                    b"local-read"
                },
                own,
                other,
                0,
            )?,
            dir: path,
            lease,
            name: if writing { SEND } else { READ },
            day: current.day,
            expected: current.signing.public(),
        };
        Ok((current, journal))
    }
    fn persist(&self, stamp: Option<Checkpoint>) -> Result<()> {
        vault::private_directory(&self.dir, false).map_err(|_| Error::Storage)?;
        let mut data = Zeroizing::new(vec![0; STAMP]);
        data[..8].copy_from_slice(&self.day.to_be_bytes());
        data[8..40].copy_from_slice(self.expected.as_bytes());
        if let Some(check) = stamp {
            data[40..48].copy_from_slice(&check.sequence.to_be_bytes());
            if let Some(sig) = check.signature {
                data[48] = 1;
                data[49..].copy_from_slice(&sig);
            }
        }
        vault::write(
            &self.dir.join(self.name),
            &self.key,
            self.name.as_bytes(),
            data,
        )
        .map_err(|_| Error::Storage)
    }
}
impl Journal for Ledger {
    type Error = Error;
    fn load(&mut self, id: EndpointId) -> Result<Option<Checkpoint>> {
        vault::private_directory(&self.dir, false).map_err(|_| Error::Storage)?;
        if id != self.expected {
            return Err(Error::Storage);
        }
        let file = self.dir.join(self.name);
        // Both files exist before the contact is saved and every update
        // replaces a whole file, so a lone missing file is damage as well.
        let data =
            vault::read(&file, &self.key, self.name.as_bytes(), STAMP + 28).map_err(|problem| {
                match problem {
                    ProfileProblem::IncompleteHistory => Error::Damaged,
                    _ if absent(&file) => Error::Damaged,
                    _ => Error::Storage,
                }
            })?;
        if data.len() != STAMP || data[48] > 1 {
            return Err(Error::Damaged);
        }
        let day = u64::from_be_bytes(data[..8].try_into().unwrap());
        if day > self.day {
            return Err(Error::Rollback);
        }
        if day < self.day {
            // A lookup can fail without learning anything. Advance the day only
            // when saving an observation or reserving a publication.
            return Ok(None);
        }
        if &data[8..40] != id.as_bytes() {
            return Err(Error::Damaged);
        }
        let sequence = i64::from_be_bytes(data[40..48].try_into().unwrap());
        if sequence == 0 && data[48..].iter().all(|x| *x == 0) {
            return Ok(None);
        }
        if sequence < 1 || (data[48] == 0 && data[49..].iter().any(|b| *b != 0)) {
            return Err(Error::Damaged);
        }
        Ok(Some(Checkpoint {
            sequence,
            signature: (data[48] == 1).then(|| data[49..].try_into().unwrap()),
        }))
    }
    fn save(
        &mut self,
        id: EndpointId,
        expected: Option<Checkpoint>,
        stamp: Checkpoint,
    ) -> Result<()> {
        let lease = self.lease.clone();
        let retired = lease.0.lock().map_err(|_| Error::Storage)?;
        if retired.stopped
            || self.load(id)? != expected
            || stamp.sequence < 1
            || expected.is_some_and(|last| {
                last.sequence > stamp.sequence
                    || (last.sequence == stamp.sequence && stamp.signature.is_some())
            })
        {
            return Err(Error::Storage);
        }
        let result = self.persist(Some(stamp));
        drop(retired);
        result
    }
}

use super::schedule::{Schedule, Ticket};
use tokio::sync::{Semaphore, SemaphorePermit};

const PROOFS_PER_PROFILE: usize = 8;
// Keep room for a different operator, even if the primary relay stalls.
const PROOFS_PER_OPERATOR: usize = PROOFS_PER_PROFILE - 2;

pub struct Proofs {
    total: Arc<Semaphore>,
    operators: std::collections::BTreeMap<u8, Arc<Semaphore>>,
}

impl Proofs {
    pub(super) fn acquire(&self, number: u8) -> Option<[SemaphorePermit<'_>; 2]> {
        let operator = self.operators.get(&number)?.try_acquire().ok()?;
        let total = self.total.try_acquire().ok()?;
        Some([operator, total])
    }
}

struct Shared {
    client: Client,
    activity: Arc<Schedule>,
}
pub struct Pool {
    active: std::sync::Weak<Shared>,
    pub proofs: Arc<Proofs>,
    activity: Arc<Schedule>,
}
#[cfg(test)]
impl Default for Pool {
    fn default() -> Self {
        Self::with_operators(IDS.into_iter())
    }
}
impl Pool {
    pub(super) fn with_operators(ids: impl Iterator<Item = u8>) -> Self {
        Self {
            active: std::sync::Weak::new(),
            proofs: Arc::new(Proofs {
                total: Arc::new(Semaphore::new(PROOFS_PER_PROFILE)),
                operators: ids
                    .map(|id| (id, Arc::new(Semaphore::new(PROOFS_PER_OPERATOR))))
                    .collect(),
            }),
            activity: Arc::new(Schedule::default()),
        }
    }
}
impl Pool {
    pub(super) fn expand(&mut self, ids: impl Iterator<Item = u8>) {
        let mut operators = self.proofs.operators.clone();
        for id in ids {
            operators
                .entry(id)
                .or_insert_with(|| Arc::new(Semaphore::new(PROOFS_PER_OPERATOR)));
        }
        self.proofs = Arc::new(Proofs {
            total: self.proofs.total.clone(),
            operators,
        });
    }

    pub fn retire(&mut self) {
        self.active = std::sync::Weak::new();
    }
    fn acquire(&mut self, seeds: &[SocketAddrV4]) -> Result<Arc<Shared>> {
        if let Some(shared) = self.active.upgrade() {
            return Ok(shared);
        }
        let shared = Arc::new(Shared {
            client: Client::open(seeds)?,
            activity: self.activity.clone(),
        });

        self.active = Arc::downgrade(&shared);
        Ok(shared)
    }
}
pub struct Service {
    approved: Vec<u8>,
    shared: Arc<Shared>,
    ticket: Ticket,
    pub prior: Option<i64>,
    dir: Directory<Ledger>,
    key: Current,
}
impl Service {
    pub fn new(
        p: &Opened,
        friend: &Friend,
        lease: Lease,
        writing: bool,
        now: u64,
        routes: &mut super::Routes,
        ticket: Ticket,
    ) -> Result<Self> {
        if !friend.can_connect() {
            return Err(Error::Configuration);
        }
        let (key, mut ledger) = Ledger::new(
            p.directory(),
            p.identity.public_key(),
            &friend.public,
            &friend.route,
            writing,
            now,
            lease,
        )?;
        let prior = ledger
            .load(key.signing.public())?
            .map(|stamp| stamp.sequence);
        let links = &routes.links;
        let shared = routes.pool.acquire(&links.seeds)?;
        Ok(Self {
            prior,
            approved: links.saved.operator_numbers().collect(),
            ticket,
            dir: shared.client.attach(ledger),
            shared,
            key,
        })
    }
    pub fn check_period(&self) -> super::Res<()> {
        match clock().and_then(|now| self.key.current_at(now.as_secs())) {
            Ok(true) => Ok(()),
            Ok(false) => Err("rollover"),
            Err(_) => Err("clock"),
        }
    }

    pub async fn post(&mut self, routes: Routes) -> Result<Validity> {
        let _busy = self.shared.activity.enter(&mut self.ticket).await;
        let sampled = std::time::Instant::now();
        let wall = clock()?;
        let issued = wall.as_secs();
        let validity = Validity::new(issued, self.key.shift, sampled, wall)?;
        self.dir
            .post(&self.key.signing, |seq| {
                self.key.encode(seq, routes, issued, &self.approved)
            })
            .await?;
        Ok(validity)
    }
    pub async fn find(
        &mut self,
        started: &std::sync::atomic::AtomicBool,
    ) -> Result<(i64, Routes, u64, Validity)> {
        let _busy = self.shared.activity.enter(&mut self.ticket).await;
        // The shifted day may have ended while this friend waited for a slot.
        if !self.key.current_at(clock()?.as_secs())? {
            return Err(Error::Clock);
        }
        started.store(true, std::sync::atomic::Ordering::Relaxed);
        let (seq, bytes) = self.dir.get(self.key.signing.public()).await?;
        // Sample only after the directory slot and all answers have arrived.
        let sampled = std::time::Instant::now();
        let wall = clock()?;
        let (pair, issued) = self
            .key
            .timed(seq, &bytes, wall.as_secs(), &self.approved)?;
        let validity = Validity::new(issued, self.key.shift, sampled, wall)?;
        self.ticket.validated();
        Ok((seq, pair, wall.as_secs().saturating_sub(issued), validity))
    }
}

/// Prepare a synthetic contact that never went through a pairing.
#[cfg(test)]
pub(in crate::runtime) fn install(p: &Opened, f: &Friend) {
    install_at(p, f, clock().unwrap().as_secs());
}

#[cfg(test)]
pub(in crate::runtime) fn install_at(p: &Opened, f: &Friend, now: u64) {
    Prepared::create(
        p.directory(),
        p.identity.public_key(),
        &f.public,
        &f.route,
        now,
    )
    .unwrap()
    .keep();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_operator_cannot_exhaust_reconnect_capacity() {
        let pool = Pool::default();
        let other = pool.proofs.clone();
        let take = |n| pool.proofs.acquire(n);
        assert!(take(0).is_none());
        for primary in IDS {
            let backup = *IDS.iter().find(|&&n| n != primary).unwrap();
            let mut active: Vec<_> = (0..6).map(|_| take(primary).unwrap()).collect();
            assert!(other.acquire(primary).is_none());
            active.push(take(backup).unwrap());
            active.push(take(backup).unwrap());
            assert!(IDS.into_iter().all(|n| take(n).is_none()));
            active.clear();
            assert!(take(primary).is_some());
        }
    }

    #[test]
    fn listener_renewal_respects_record_age_and_lookup_period_on_both_clocks() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let window = super::super::LISTEN_WINDOW;
        let wall = Duration::from_secs(DAY + 100);
        let valid = Validity::new(wall.as_secs(), 0, now, wall).unwrap();
        assert!(valid.covers_at(now, wall, window));
        let near_expiry = Duration::from_secs(MAX_AGE) - window;
        assert!(!valid.covers_at(now, wall + near_expiry, window));
        assert!(!valid.covers_at(now + near_expiry, wall, window));
        let next = Duration::from_secs(2 * DAY) - window;
        let last = Validity::new(next.as_secs(), 0, now, next).unwrap();
        assert!(!last.covers_at(now, next, window));
    }
    const TIME: u64 = 1780000000;

    fn scratch() -> PathBuf {
        let path = std::env::temp_dir().join(vault::hex(&vault::random::<16>().unwrap()));
        vault::private_directory(&path, true).unwrap();
        path
    }
    fn routes() -> Routes {
        [IDS[0], IDS[1]].map(|number| RelayRoute {
            number,
            endpoint: *SecretKey::generate().public().as_bytes(),
        })
    }
    fn link() -> Current {
        Current::new(&Secret::new([11; 32]), b"from", b"to", TIME).unwrap()
    }
    #[test]
    fn listener_keys_expire_at_the_shifted_day_boundary() {
        let key = link();
        let start = key.day * DAY - key.shift;
        assert!(!key.current_at(start - 1).unwrap());
        assert!(key.current_at(start).unwrap());
        assert!(key.current_at(start + DAY - 1).unwrap());
        assert!(!key.current_at(start + DAY).unwrap());
        assert!(key.current_at(0).is_err());
        assert!(key.current_at(u64::MAX).is_err());
    }

    #[test]
    fn only_a_current_record_and_a_free_slot_admit_a_saved_dial() {
        use super::super::probe_saved;
        use std::time::{Duration, Instant};

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let pair = routes();
            let operators = pair.map(|route| {
                let url = format!("http://127.0.0.1:{}/", route.number)
                    .parse()
                    .unwrap();
                (route.number, url)
            });
            let connector =
                damson_relay::Connector::new(rt.handle().clone(), 1, operators).unwrap();
            let end = Instant::now() + Duration::from_secs(5);
            let record = Validity {
                earliest: 0,
                ends: u64::MAX,
                until: end,
            };
            let expired = Validity {
                until: Instant::now(),
                ..record
            };
            let past = Validity { ends: 0, ..record };
            for invalid in [expired, past] {
                assert!(probe_saved(&connector, pair, invalid).unwrap().is_none());
                assert_eq!(connector.available_slots(), 1);
            }

            let held = connector.try_connect(pair[0], end).unwrap();
            for _ in 0..3 {
                assert!(probe_saved(&connector, pair, record).unwrap().is_none());
            }
            drop(held);
            let probe = probe_saved(&connector, pair, record).unwrap().unwrap();
            assert_eq!(connector.available_slots(), 0);
            drop(probe);
            connector.close(end).await.unwrap();
        });
    }

    #[test]
    fn only_a_matching_friend_can_read_a_current_record() {
        let own = link();
        let other = link();
        let secret = Secret::new([11; 32]);
        let pair = routes();
        let blob = own.encode(74, pair, TIME, &IDS).unwrap();
        assert_eq!(blob.len(), 103);
        assert!(other.decode(74, &blob, TIME, &IDS).unwrap() == pair);
        assert!(blob != own.encode(74, pair, TIME, &IDS).unwrap());
        for v in pair {
            assert!(!blob.windows(32).any(|s| s == v.endpoint));
        }
        for key in [
            Current::new(&secret, b"to", b"from", TIME).unwrap(),
            Current::new(&secret, b"fro", b"mto", TIME).unwrap(),
            Current::new(&secret, b"from", b"to", TIME + DAY).unwrap(),
            Current::new(&secret, b"from", b"to", TIME - DAY).unwrap(),
            Current::new(&Secret::new([12; 32]), b"from", b"to", TIME).unwrap(),
        ] {
            assert!(key.signing.public() != own.signing.public());
            assert!(key.body != own.body);
            assert!(key.decode(74, &blob, TIME, &IDS).is_err());
        }
        let fixed = derive(&secret, b"body", b"from", b"to", own.day).unwrap();
        for usage in [
            b"offset".as_slice(),
            b"label",
            b"local-write",
            b"local-read",
        ] {
            assert!(fixed != derive(&secret, usage, b"from", b"to", own.day).unwrap());
        }
    }
    #[test]
    fn altered_bytes_truncation_or_sequence_cannot_be_used() {
        let key = link();
        let blob = key.encode(10, routes(), TIME, &IDS).unwrap();
        for i in 0..103 {
            let mut altered = blob.clone();
            altered[i] ^= 1;
            assert!(key.decode(10, &altered, TIME, &IDS).is_err());
            assert!(key.decode(10, &blob[..i], TIME, &IDS).is_err());
        }
        for n in [-1, 0, 9, 11, i64::MAX] {
            assert!(key.decode(n, &blob, TIME, &IDS).is_err());
        }
        let mut too_long = blob.clone();
        too_long.push(0);
        assert!(key.decode(10, &too_long, TIME, &IDS).is_err());
    }
    #[test]
    fn both_destinations_must_still_be_allowed() {
        let key = link();
        let pair = routes();
        let blob = key.encode(1, pair, TIME, &IDS).unwrap();
        for approved in [&IDS[0..1], &IDS[1..], &[]] {
            assert!(matches!(
                key.decode(1, &blob, TIME, approved),
                Err(Error::Unapproved)
            ));
        }
        let mut raw = vec![1];
        raw.extend_from_slice(&TIME.to_be_bytes());
        for r in pair {
            raw.push(r.number);
            raw.extend_from_slice(&r.endpoint);
        }
        let reject = |mut v: Vec<u8>| {
            let blob = key.encrypt(1, &mut v).unwrap();
            assert!(key.decode(1, &blob, TIME, &IDS).is_err());
        };
        for (i, b) in [(0, 2), (9, 0), (42, 0), (42, pair[0].number), (9, 255)] {
            let mut v = raw.clone();
            v[i] = b;
            reject(v);
        }
        let mut v = raw.clone();
        v[10..42].fill(0);
        reject(v);
        let mut v = raw.clone();
        v[43..].copy_from_slice(&pair[0].endpoint);
        reject(v);
        let invalid = (1..=255u8)
            .find(|b| EndpointId::from_bytes(&[*b; 32]).is_err())
            .unwrap();
        raw[43..].fill(invalid);
        reject(raw);
    }
    #[test]
    fn unsatisfied_future_lookup_cannot_replace_the_last_checkpoint() {
        let root = scratch();
        let name = "checkpoint";
        let file = root.join(name);
        let id = SecretKey::generate().public();
        let mut ledger = Ledger {
            key: Secret::new(vault::random().unwrap()),
            name,
            dir: root.clone(),
            lease: Lease::default(),
            day: 11,
            expected: id,
        };
        let mark = Checkpoint {
            sequence: 42,
            signature: Some(vault::random().unwrap()),
        };
        ledger.persist(Some(mark)).unwrap();
        let original = std::fs::read(&file).unwrap();
        ledger.day = 401;
        ledger.expected = SecretKey::generate().public();
        let found = ledger.load(ledger.expected).unwrap();
        let after = std::fs::read(&file).unwrap();
        ledger.day = 11;
        ledger.expected = id;
        let old = ledger.load(id);
        std::fs::remove_file(&file).unwrap();
        fs::remove_dir(&root).unwrap();
        assert!(found.is_none());
        assert!(original == after);
        assert!(matches!(old,Ok(Some(s)) if s==mark));
    }

    #[test]
    fn journal_errors_distinguish_missing_damaged_and_unreadable_records() {
        let (own, other) = (b"first", b"second");
        let root = scratch();
        let route = Secret::new(vault::random().unwrap());
        let load = |dir: &Path| {
            let lease = Lease::default();
            let (_, mut journal) = Ledger::new(dir, own, other, &route, true, 12345, lease)?;
            let id = journal.expected;
            journal.load(id)
        };
        assert!(load(&root) == Err(Error::Missing));
        // A profile directory that is gone proves nothing about its contacts.
        assert!(load(&root.join("absent")) == Err(Error::Storage));
        Prepared::create(&root, own, other, &route, 12345)
            .unwrap()
            .keep();
        assert!(load(&root) == Ok(None));

        let path = location(&root, own, other, &route).unwrap();
        let file = path.join(SEND);
        let original = fs::read(&file).unwrap();
        let mut altered = original.clone();
        altered[20] ^= 1;
        let foreign = fs::read(path.join(READ)).unwrap();
        for bytes in [&altered, &foreign, &original[..40].to_vec(), &Vec::new()] {
            fs::write(&file, bytes).unwrap();
            assert!(load(&root) == Err(Error::Damaged));
            assert!(&fs::read(&file).unwrap() == bytes);
        }
        fs::remove_file(&file).unwrap();
        assert!(load(&root) == Err(Error::Damaged) && absent(&file));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let allow = |path: &Path, mode| {
                fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap()
            };
            fs::write(&file, &original).unwrap();
            for (denied, usual) in [(&file, 0o600), (&path, 0o700)] {
                allow(denied, 0);
                assert!(load(&root) == Err(Error::Storage));
                allow(denied, usual);
            }
            allow(&file, 0o600);
            assert!(load(&root) == Ok(None));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_a_fresh_pairing_can_initialize_a_missing_journal() {
        let own = b"first";
        let other = b"second";
        let root = scratch();
        let dir = root.as_path();
        let route = Secret::new(vault::random().unwrap());
        let next = Secret::new(vault::random().unwrap());
        let make = |secret| Prepared::create(dir, own, other, secret, 12345);
        let work = |secret, writing| {
            Ledger::new(dir, own, other, secret, writing, 12345, Lease::default())
                .unwrap()
                .1
        };
        let old_path = location(dir, own, other, &route).unwrap();
        let new_path = location(dir, own, other, &next).unwrap();
        assert!(old_path != new_path);
        assert!(Ledger::new(dir, own, other, &route, true, 12345, Lease::default()).is_err());
        make(&route).unwrap().keep();
        let mut old = work(&route, true);
        let id = old.expected;
        let mark = Checkpoint {
            sequence: 77,
            signature: Some(vault::random().unwrap()),
        };
        old.save(id, None, mark).unwrap();
        assert!(make(&route).is_err());
        // Aborting a staged replacement leaves the old route fully usable.
        drop(make(&next).unwrap());
        assert!(!new_path.try_exists().unwrap());
        assert!(old.load(id).unwrap() == Some(mark));
        // Preparation of a fresh pair never writes to the original files.
        make(&next).unwrap().keep();
        let mut fresh = work(&next, true);
        assert!(fresh.load(fresh.expected).unwrap().is_none());
        let mut read = work(&next, false);
        assert!(read.load(read.expected).unwrap().is_none());
        old.lease.retire();
        let later = Checkpoint {
            sequence: 78,
            ..mark
        };
        assert!(old.save(id, Some(mark), later).is_err());
        assert!(old.load(id).unwrap() == Some(mark));
        fresh.save(fresh.expected, None, mark).unwrap();
        assert!(fresh.load(fresh.expected).unwrap() == Some(mark));
        assert!(read.load(read.expected).unwrap().is_none());
        let original = fs::read(new_path.join(SEND)).unwrap();
        fs::copy(old_path.join(SEND), new_path.join(SEND)).unwrap();
        assert!(fresh.load(fresh.expected).is_err());
        fs::write(new_path.join(SEND), original).unwrap();
        fs::remove_file(new_path.join(READ)).unwrap();
        assert!(read.load(read.expected).is_err());
        assert!(make(&next).is_err());
        assert!(fresh.load(fresh.expected).unwrap() == Some(mark));
        discard(&old_path).unwrap();
        discard(&new_path).unwrap();
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn dropping_a_proof_frees_only_its_slot_and_retiring_stops_new_work() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let count = Arc::new(AtomicUsize::new(0));
        let lease = Lease::default();
        let begin = || {
            let count = count.clone();
            lease.enter(Box::new(move || {
                count.fetch_add(1, SeqCst);
            }))
        };
        let mut jobs: Vec<_> = (0..4).map(|_| begin().unwrap()).collect();
        assert!(begin().is_none());
        drop(jobs.remove(1));
        assert_eq!(count.load(SeqCst), 0);
        jobs.push(begin().unwrap());
        lease.retire();
        assert_eq!(count.load(SeqCst), 4);
        drop(jobs);
        lease.retire();
        assert_eq!(count.load(SeqCst), 4);
        assert!(begin().is_none());
    }
    #[test]
    fn clock_and_rotation_boundaries() {
        let key = link();
        let mid = key.day * DAY + DAY / 2 - key.shift;
        let pair = routes();
        let blob = key.encode(1, pair, mid, &IDS).unwrap();
        for t in [mid - 30, mid, mid + 299] {
            assert!(key.decode(1, &blob, t, &IDS).unwrap() == pair);
        }
        for t in [mid - 31, mid + 300, u64::MAX, 0] {
            assert!(key.decode(1, &blob, t, &IDS).is_err());
        }
        let change = mid + DAY / 2;
        let prior = key.encode(2, pair, change - 1, &IDS).unwrap();
        assert!(key.decode(2, &prior, change, &IDS).is_err());
        assert!(key.encode(3, pair, change, &IDS).is_err());
        assert!(key.encode(3, pair, mid - DAY, &IDS).is_err());
    }
    #[test]
    fn journal_does_not_conflate_missing_or_corrupt_state_with_new() {
        let root = scratch();
        let name = "checkpoint";
        let file = root.join(name);
        let id = SecretKey::generate().public();
        let mut ledger = Ledger {
            key: Secret::new(vault::random().unwrap()),
            name,
            dir: root.clone(),
            lease: Lease::default(),
            day: 11,
            expected: id,
        };
        assert!(ledger.load(id).is_err());
        ledger.persist(None).unwrap();
        assert!(ledger.load(id).unwrap().is_none());
        let mark = Checkpoint {
            sequence: 42,
            signature: Some(vault::random().unwrap()),
        };
        ledger.save(id, None, mark).unwrap();
        let seen = ledger.load(id).unwrap();
        assert!(seen == Some(mark));
        assert!(ledger.save(id, None, mark).is_err());
        assert!(
            ledger
                .save(
                    id,
                    seen,
                    Checkpoint {
                        sequence: 41,
                        ..mark
                    }
                )
                .is_err()
        );
        assert!(ledger.save(id, seen, mark).is_err());
        ledger
            .save(
                id,
                seen,
                Checkpoint {
                    signature: None,
                    ..mark
                },
            )
            .unwrap();
        assert!(ledger.load(id).unwrap().unwrap().signature.is_none());
        ledger.day = 12;
        let next = SecretKey::generate().public();
        ledger.expected = next;
        assert!(ledger.load(ledger.expected).unwrap().is_none());
        ledger.save(next, None, mark).unwrap();
        ledger.day = 11;
        ledger.expected = id;
        assert!(matches!(ledger.load(id), Err(Error::Rollback)));
        ledger.day = 12;
        ledger.expected = next;
        assert!(ledger.load(next).unwrap() == Some(mark));
        let mut bytes = fs::read(&file).unwrap();
        assert_eq!(bytes.len(), 141);
        bytes[30] ^= 1;
        fs::write(&file, bytes).unwrap();
        assert!(ledger.load(next).is_err());
        fs::remove_file(&file).unwrap();
        fs::remove_dir(&root).unwrap();
        assert!(ledger.load(next).is_err());
    }
}
