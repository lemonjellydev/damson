//! Temporary invitations over loopback or a pair of selected relay endpoints.
//!
//! Parsing a code does no I/O. Only an explicit send starts a request. Run
//! network operations on a worker and never log codes or comparison values.
//! Treat pending requests as unverified. A forwarded code can reach anyone.
//!
//! Drop interrupt handles as soon as the operation ends, including on failure.
//! A local handle keeps a duplicate of the socket open. Calling the handle
//! closes the stream even if a later operation has taken ownership.

use crate::{
    CertificateDer, Identity, RelayStream, Role, Session,
    stream::Wire,
    tls::{self, InvitationKey, Link},
};
use aws_lc_rs::{constant_time::verify_slices_are_equal, rand};
use damson_core::PeerId;
use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

pub const LIFETIME: Duration = Duration::from_secs(15 * 60);
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PENDING: usize = 8;
const MAX_ATTEMPTS: usize = 32;
pub(crate) const MAX_CERT: usize = 16 * 1024;
const READY: u8 = 1;
const DECLINED: u8 = 2;
const APPROVED: u8 = 3;

// Format version, loopback port, SHA-256 pin of the fresh invitation key, random secret.
const VERSION: u8 = 1;
// Refuse earlier frame formats before either side stores a contact.
const PROFILE_VERSION: u8 = 7;
const RELAY_VERSION: u8 = 8;
const RELAY_SIZE: usize = SIZE + 2 * 32;

/// Longest supported invitation in lowercase hexadecimal, without spaces.
pub const MAX_CODE_BYTES: usize = RELAY_SIZE * 2;

/// Single-line display names are labels, never identity checks.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.chars().count() <= 32
        && damson_core::frame::valid_line(name)
        && !name.contains(['\u{200c}', '\u{200d}'])
}

fn send_name(link: &mut Link, name: &str, until: Instant) -> io::Result<()> {
    if !valid_name(name) {
        return Err(invalid());
    }
    let mut bytes = vec![name.len() as u8];
    bytes.extend_from_slice(name.as_bytes());
    link.write(&bytes, until)
}
fn read_name(link: &mut Link, until: Instant) -> io::Result<String> {
    link.read(until, |r| {
        let mut len = [0];
        r.read_exact(&mut len)?;
        if !(1..=128).contains(&len[0]) {
            return Err(invalid());
        }
        let mut bytes = vec![0; len[0] as usize];
        r.read_exact(&mut bytes)?;
        let name = String::from_utf8(bytes).map_err(|_| invalid())?;
        if !valid_name(&name) {
            return Err(invalid());
        }
        Ok(name)
    })
}
const SIZE: usize = 1 + 2 + 32 + 32;
pub struct Code(Vec<u8>);

/// One temporary endpoint. Numbers refer to entries in the application's
/// trusted relay list. The code never supplies a network address.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RelayRoute {
    pub number: u8,
    pub endpoint: [u8; 32],
}

impl RelayRoute {
    pub(crate) fn valid(&self) -> bool {
        self.number != 0 && self.endpoint != [0; 32]
    }
}

/// A distinct code type prevents treating an operator number as a TCP port.
pub struct RelayCode(Code);

impl RelayCode {
    /// Validate the complete pair against the local operator list, including
    /// endpoint key encoding and independent operators, before any lookup or dial.
    pub fn parse(text: &str, approve: impl FnOnce([RelayRoute; 2]) -> bool) -> io::Result<Self> {
        let code = Code::decode(text, RELAY_SIZE)?;
        let routes = code.routes()?;
        if !approve(routes) {
            return Err(refused());
        }
        Ok(Self(code))
    }

    pub fn routes(&self) -> [RelayRoute; 2] {
        self.0.routes().expect("validated relay invitation")
    }

    /// The caller owns route selection and must prevent direct addressing.
    /// Use the chosen, already probed connection once. After starting this
    /// operation, never automatically send the request on a second route.
    pub fn begin_request(
        self,
        profile: &Identity,
        stream: impl RelayStream,
        deadline: Instant,
    ) -> io::Result<Opening> {
        if !self.routes().contains(&stream.route()) {
            return Err(refused());
        }
        self.0
            .begin(profile, deadline, Some(Wire::Relay(Box::new(stream))))
    }
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
fn refused() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}
fn timeout() -> io::Error {
    io::ErrorKind::TimedOut.into()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(result, "{b:02x}").expect("writing to a string");
    }
    result
}

/// One outgoing handshake. Dropping it interrupts socket I/O and joins the
/// worker. Call cancel and poll to stop it without waiting on the caller.
pub struct Opening {
    state: Arc<Mutex<OpeningState>>,
    job: Option<std::thread::JoinHandle<io::Result<Waiting>>>,
}

enum OpeningState {
    Connecting,
    Connected(Box<dyn FnOnce() + Send>),
    Stopped,
}

impl Opening {
    /// Stop before the approval exchange. Bytes already sent cannot be recalled.
    pub fn cancel(&mut self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if let OpeningState::Connected(interrupt) =
            std::mem::replace(&mut *state, OpeningState::Stopped)
        {
            interrupt();
        }
    }

    /// A successful result means the listener acknowledged the request.
    pub fn poll(&mut self) -> Option<io::Result<Waiting>> {
        if !self.job.as_ref()?.is_finished() {
            return None;
        }
        let result = self.job.take()?.join().unwrap_or_else(|_| Err(refused()));
        Some(match self.state.lock() {
            Ok(mut state) => {
                // Hand the only live socket to Waiting. A later cancel must
                // neither interrupt that owner nor keep its connection open.
                match std::mem::replace(&mut *state, OpeningState::Stopped) {
                    OpeningState::Stopped => Err(io::ErrorKind::Interrupted.into()),
                    _ => result,
                }
            }
            Err(_) => Err(refused()),
        })
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            self.cancel();
            let _ = job.join();
        }
    }
}

impl Code {
    fn new(port: u16, pin: [u8; 32]) -> io::Result<Self> {
        Self::header(VERSION, port.to_be_bytes(), pin)
    }

    // One TCP port or two operator numbers, followed by the pin and secret.
    // Relay invitations append both temporary endpoint keys to this header.
    fn header(version: u8, destination: [u8; 2], pin: [u8; 32]) -> io::Result<Self> {
        let mut bytes = vec![0; SIZE];
        bytes[0] = version;
        bytes[1..3].copy_from_slice(&destination);
        bytes[3..35].copy_from_slice(&pin);
        rand::fill(&mut bytes[35..]).map_err(|_| refused())?;
        Ok(Self(bytes))
    }

    /// Accept only the complete code emitted by this version. Drop it to decline.
    pub fn parse(text: &str) -> io::Result<Self> {
        let code = Self::decode(text, SIZE)?;
        if !matches!(code.0[0], VERSION | PROFILE_VERSION) || code.port() == 0 {
            return Err(invalid());
        }
        Ok(code)
    }

    fn decode(text: &str, size: usize) -> io::Result<Self> {
        if text.len() != 2 * size
            || !text
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(invalid());
        }
        let mut bytes = vec![0; size];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).map_err(|_| invalid())?;
        }
        Ok(Self(bytes))
    }

    fn routes(&self) -> io::Result<[RelayRoute; 2]> {
        if self.0.len() != RELAY_SIZE || self.0[0] != RELAY_VERSION {
            return Err(invalid());
        }
        let route = |i: usize| -> io::Result<RelayRoute> {
            let start = SIZE + i * 32;
            let number = self.0[1 + i];
            let endpoint = self.0[start..start + 32]
                .try_into()
                .map_err(|_| invalid())?;
            let route = RelayRoute { number, endpoint };
            route.valid().then_some(route).ok_or_else(invalid)
        };
        let pair = [route(0)?, route(1)?];
        if pair[0].number == pair[1].number || pair[0].endpoint == pair[1].endpoint {
            return Err(invalid());
        }
        Ok(pair)
    }

    fn port(&self) -> u16 {
        u16::from_be_bytes([self.0[1], self.0[2]])
    }

    /// Contact only the pinned invitation listener. Sending discloses this
    /// profile's public certificate to the inviter, even if they later decline.
    pub fn send_request(self, profile: &Identity, deadline: Instant) -> io::Result<Waiting> {
        self.request(profile, deadline, None, None)
    }

    /// Start the same explicit request on a worker with a cancellation handle.
    pub fn begin_request(self, profile: &Identity, deadline: Instant) -> io::Result<Opening> {
        self.begin(profile, deadline, None)
    }

    fn begin(
        self,
        profile: &Identity,
        deadline: Instant,
        route: Option<Wire>,
    ) -> io::Result<Opening> {
        let profile = profile.clone();
        let state = Arc::new(Mutex::new(OpeningState::Connecting));
        let cancel = state.clone();
        let job = std::thread::Builder::new()
            .spawn(move || self.request(&profile, deadline, Some(&cancel), route))?;
        Ok(Opening {
            state,
            job: Some(job),
        })
    }

    fn request(
        self,
        profile: &Identity,
        deadline: Instant,
        cancel: Option<&Mutex<OpeningState>>,
        route: Option<Wire>,
    ) -> io::Result<Waiting> {
        if let Some(state) = cancel
            && matches!(*state.lock().map_err(|_| refused())?, OpeningState::Stopped)
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if !(1..=MAX_CERT).contains(&profile.certificate.len()) {
            return Err(invalid());
        }
        if profile.is_raw() != (self.0[0] != VERSION)
            || (self.0[0] == RELAY_VERSION) != route.is_some()
        {
            return Err(invalid());
        }
        let until = deadline.min(Instant::now() + REQUEST_TIMEOUT);
        let stream = match route {
            Some(stream) => stream,
            None => {
                let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port()));
                TcpStream::connect_timeout(
                    &address,
                    until
                        .checked_duration_since(Instant::now())
                        .ok_or_else(timeout)?,
                )?
                .into()
            }
        };
        if let Some(cancel) = cancel {
            let mut state = cancel.lock().map_err(|_| refused())?;
            if matches!(*state, OpeningState::Stopped) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            *state = OpeningState::Connected(stream.interrupt()?);
        }
        let pin = self.0[3..35].try_into().map_err(|_| invalid())?;
        let mut link = tls::connect(stream, pin, profile, until)?;
        link.write(&self.0, until)?;
        if profile.is_raw() {
            send_name(&mut link, &profile.name, until)?;
        }
        if status(&mut link, until)? != READY {
            return Err(refused());
        }
        let request = RequestId(link.request_id()?);
        Ok(Waiting {
            link,
            request,
            profile: profile.clone(),
            code: self,
            deadline: Instant::now() + LIFETIME,
        })
    }
}

fn status(link: &mut Link, deadline: Instant) -> io::Result<u8> {
    let mut bytes = [0];
    link.read(deadline, |r| r.read_exact(&mut bytes))?;
    Ok(bytes[0])
}

fn send_cert(link: &mut Link, cert: &CertificateDer<'_>, deadline: Instant) -> io::Result<()> {
    if !(1..=MAX_CERT).contains(&cert.len()) {
        return Err(invalid());
    }
    link.write(&(cert.len() as u16).to_be_bytes(), deadline)?;
    link.write(cert.as_ref(), deadline)
}

fn parse_cert(r: &mut dyn std::io::Read) -> io::Result<CertificateDer<'static>> {
    let mut size = [0; 2];
    r.read_exact(&mut size)?;
    let len = u16::from_be_bytes(size) as usize;
    if !(1..=MAX_CERT).contains(&len) {
        return Err(invalid());
    }
    let mut bytes = vec![0; len];
    r.read_exact(&mut bytes)?;
    Ok(CertificateDer::from(bytes))
}

/// Identifies just one pending channel. Compare with the requester over
/// an independent channel to distinguish simultaneous requests.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct RequestId([u8; 32]);

impl RequestId {
    pub fn comparison(&self) -> String {
        hex(&self.0)
    }
}

/// Keep this handle while waiting for an explicit decision. Drop to disconnect.
pub struct Waiting {
    link: Link,
    request: RequestId,
    profile: Identity,
    code: Code,
    deadline: Instant,
}

impl Waiting {
    /// Interrupt this request's stream while waiting for the decision.
    /// Drop the handle unused before handing off a successful contact.
    pub fn interrupter(&self) -> io::Result<Box<dyn FnOnce() + Send>> {
        self.link.interrupter()
    }

    pub fn id(&self) -> RequestId {
        self.request
    }

    /// Poll for a decision, an expired request or a closed socket.
    pub fn ready(&mut self) -> bool {
        Instant::now() >= self.deadline || !self.link.waiting()
    }

    /// Start waiting immediately. Approval allows five seconds for mutual
    /// confirmation, capped by the remaining invitation lifetime.
    /// None means an explicit decline. ConnectionAborted means the link was
    /// lost before approval. Never infer a friendship from a lost reply.
    pub fn decision(mut self, deadline: Instant) -> io::Result<Option<Contact>> {
        let deadline = deadline.min(self.deadline);
        // Until the approval byte arrives this side has not confirmed the
        // inner handshake, so a dropped request cannot have been saved.
        match status(&mut self.link, deadline).map_err(|_| io::ErrorKind::ConnectionAborted)? {
            DECLINED => return Ok(None),
            APPROVED => {}
            _ => return Err(invalid()),
        }
        self.confirm_approval(deadline).map(Some).map_err(|e| {
            // The OS can also report ConnectionAborted later in the exchange.
            // Reserve that signal for requests known to have gone unanswered.
            if e.kind() == io::ErrorKind::ConnectionAborted {
                io::Error::other(e)
            } else {
                e
            }
        })
    }

    fn confirm_approval(mut self, deadline: Instant) -> io::Result<Contact> {
        let until = deadline.min(Instant::now() + REQUEST_TIMEOUT);
        let expected = self.link.read(until, parse_cert)?;
        let name = if self.profile.is_raw() {
            read_name(&mut self.link, until)?
        } else {
            String::new()
        };
        Contact::confirm(
            self.link,
            Role::Client,
            self.profile,
            expected,
            name,
            &self.code,
            until,
        )
    }
}

struct Pending {
    name: String,
    link: Link,
    proven: CertificateDer<'static>,
}

// The listener can still revoke, decline and expire while a new caller
// is proving key possession. A canceled handshake cannot publish a request.
struct Incoming {
    sequence: u64,
    task: Task<(Pending, RequestId)>,
    acknowledging: Option<RequestId>,
    replaces: Option<RequestId>,
    until: Instant,
}

// Revoking an invitation interrupts the outstanding I/O before joining its worker.
struct Task<T> {
    cancel: Option<Box<dyn FnOnce() + Send>>,
    job: Option<std::thread::JoinHandle<io::Result<T>>>,
}

impl<T> Task<T> {
    fn finished(&self) -> bool {
        self.job.as_ref().is_some_and(|job| job.is_finished())
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            if !job.is_finished()
                && let Some(interrupt) = self.cancel.take()
            {
                interrupt();
            }
            let _ = job.join();
        }
    }
}

struct Active {
    // At most MAX_ATTEMPTS proven keys. Remember newer requests even after
    // decline so a slower handshake cannot undo the decision.
    latest: HashMap<Vec<u8>, u64>,
    sequence: u64,
    incoming: [Option<Incoming>; 2],
    declines: Vec<Task<()>>,
    profile: Identity,
    key: InvitationKey,
    code: Code,
    pending: HashMap<RequestId, Pending>,
    remaining: usize,
    expires: Expiry,
}

struct Expiry {
    last: Instant,
    wall: SystemTime,
    left: Duration,
}

impl Expiry {
    fn new(last: Instant, wall: SystemTime) -> Self {
        Self {
            last,
            wall,
            left: LIFETIME,
        }
    }

    // Some monotonic clocks pause during sleep. Count the larger elapsed
    // interval on each poll, failing closed if either clock moved backward.
    fn remaining_at(&mut self, now: Instant, wall: SystemTime) -> Option<Duration> {
        let elapsed = now
            .checked_duration_since(self.last)?
            .max(wall.duration_since(self.wall).ok()?);
        self.last = now;
        self.wall = wall;
        self.left = self.left.saturating_sub(elapsed);
        (!self.left.is_zero()).then_some(self.left)
    }
}

/// One serial owner controls all decisions for a code. Poll expiry on the
/// worker even while idle. Dropping or revoking closes pending connections.
pub struct Invitation(Option<Active>);

impl Invitation {
    /// Use a dedicated listener bound to IPv4 localhost and an ephemeral port.
    /// The caller owns its accept loop, timeouts and shutdown.
    pub fn create(profile: &Identity, listener: &TcpListener) -> io::Result<Self> {
        if !(1..=MAX_CERT).contains(&profile.certificate.len()) {
            return Err(invalid());
        }
        let address = listener.local_addr()?;
        if address.ip() != Ipv4Addr::LOCALHOST {
            return Err(refused());
        }
        let key = InvitationKey::generate()?;
        let mut code = Code::new(address.port(), key.pin)?;
        if profile.is_raw() {
            code.0[0] = PROFILE_VERSION;
        }
        Ok(Self::with_key(profile, key, code))
    }

    /// Both preapproved endpoints share one temporary pin, lifetime, attempt
    /// budget and approval. Use a fresh endpoint for each route, per invitation.
    pub fn create_relayed(profile: &Identity, routes: [RelayRoute; 2]) -> io::Result<Self> {
        if !profile.is_raw() || !(1..=MAX_CERT).contains(&profile.certificate.len()) {
            return Err(invalid());
        }
        let key = InvitationKey::generate()?;
        let mut code = Code::header(RELAY_VERSION, routes.map(|r| r.number), key.pin)?;
        for route in routes {
            code.0.extend_from_slice(&route.endpoint);
        }
        code.routes()?;
        Ok(Self::with_key(profile, key, code))
    }

    fn with_key(profile: &Identity, key: InvitationKey, code: Code) -> Self {
        Self(Some(Active {
            latest: HashMap::new(),
            sequence: 0,
            incoming: [None, None],
            declines: Vec::new(),
            profile: profile.clone(),
            key,
            code,
            pending: HashMap::new(),
            remaining: MAX_ATTEMPTS,
            expires: Expiry::new(Instant::now(), SystemTime::now()),
        }))
    }

    fn active(&mut self) -> io::Result<(&mut Active, Instant)> {
        let now = Instant::now();
        let active = self.0.as_mut().ok_or_else(refused)?;
        active.declines.retain(|task| !task.finished());
        active.pending.retain(|_, pending| pending.link.waiting());
        if active.remaining == 0
            && active.pending.is_empty()
            && active.declines.is_empty()
            && active.incoming.iter().all(Option::is_none)
        {
            self.revoke();
            return Err(refused());
        }
        let remaining = active.expires.remaining_at(now, SystemTime::now());
        let Some(time) = remaining else {
            self.revoke();
            return Err(timeout());
        };
        Ok((self.0.as_mut().ok_or_else(refused)?, now + time))
    }

    /// Discard disconnected requests. Retire on expiry, an observed clock
    /// rollback, or exhaustion of the attempt budget with no decisions left.
    pub fn is_active(&mut self) -> bool {
        self.active().is_ok()
    }

    pub fn code(&mut self) -> io::Result<String> {
        let (active, _) = self.active()?;
        if active.remaining == 0 {
            return Err(refused());
        }
        Ok(hex(&active.code.0))
    }

    pub fn revoke(&mut self) {
        self.0 = None;
    }

    /// Accept a request on the original listener after verifying profile
    /// key ownership. The person behind that key is still unverified.
    /// Service local decisions between accepts. This call can block up to
    /// five seconds, or less if given an earlier deadline.
    pub fn receive(&mut self, stream: TcpStream, deadline: Instant) -> io::Result<RequestId> {
        self.begin_receive(stream, deadline)?;
        // The synchronous API waits for both authentication and the ready byte.
        loop {
            if let Some(id) = self.finish_receive(0, |_| true)? {
                return Ok(id);
            }
        }
    }

    /// Start at most one bounded handshake without blocking the invitation owner.
    pub fn begin_receive(&mut self, stream: TcpStream, deadline: Instant) -> io::Result<()> {
        let (active, expires) = self.active()?;
        if active.code.0[0] == RELAY_VERSION
            || stream.local_addr()? != SocketAddr::from((Ipv4Addr::LOCALHOST, active.code.port()))
            || !stream.peer_addr()?.ip().is_loopback()
        {
            return Err(refused());
        }
        Self::start(active, 0, stream.into(), deadline.min(expires))
    }

    /// Permit one handshake per selected endpoint. A silent connection on
    /// either endpoint cannot occupy the other endpoint's handshake slot.
    /// If probing, answer on the first read after admission. The stream is
    /// dropped without reading when its slot is busy.
    pub fn begin_relay_receive(
        &mut self,
        stream: impl RelayStream,
        deadline: Instant,
    ) -> io::Result<()> {
        let (active, expires) = self.active()?;
        let route = stream.route();
        let slot = active
            .code
            .routes()?
            .iter()
            .position(|r| *r == route)
            .ok_or_else(refused)?;
        Self::start(
            active,
            slot,
            Wire::Relay(Box::new(stream)),
            deadline.min(expires),
        )
    }

    fn start(active: &mut Active, slot: usize, stream: Wire, deadline: Instant) -> io::Result<()> {
        // A proven retry can replace its own pending request, even at capacity.
        if active.remaining == 0 || active.incoming[slot].is_some() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        active.sequence = active.sequence.checked_add(1).ok_or_else(refused)?;
        let until = deadline.min(Instant::now() + REQUEST_TIMEOUT);
        let key = active.key.clone();
        let raw = active.profile.is_raw();
        let expected = active.code.0.clone();
        let cancel = Some(stream.interrupt()?);
        let job = std::thread::Builder::new().spawn(move || {
            let mut link = key.accept(stream, until, raw)?;
            let mut code = vec![0; expected.len()];
            link.read(until, |r| r.read_exact(&mut code))?;
            verify_slices_are_equal(&code, &expected).map_err(|_| refused())?;
            let name = if raw {
                read_name(&mut link, until)?
            } else {
                String::new()
            };
            let proven = link.requester()?;
            let id = RequestId(link.request_id()?);
            Ok((Pending { name, link, proven }, id))
        })?;
        active.incoming[slot] = Some(Incoming {
            sequence: active.sequence,
            task: Task {
                cancel,
                job: Some(job),
            },
            acknowledging: None,
            replaces: None,
            until,
        });
        Ok(())
    }

    /// None means there is no completed handshake. Service local commands first.
    pub fn poll_receive(&mut self) -> Option<io::Result<RequestId>> {
        self.poll_receive_if(|_| true)
    }

    /// Check the authenticated credential before acknowledging a request.
    /// Rejected requests spend an attempt without taking a pending slot.
    pub fn poll_receive_if(
        &mut self,
        allow: impl FnOnce(&[u8]) -> bool,
    ) -> Option<io::Result<RequestId>> {
        // Give both routes a turn even if one route keeps completing first.
        let (slot, _) = self
            .0
            .as_ref()?
            .incoming
            .iter()
            .enumerate()
            .filter_map(|(slot, entry)| Some((slot, entry.as_ref()?)))
            .filter(|(_, entry)| entry.task.finished())
            .min_by_key(|(_, entry)| entry.sequence)?;
        self.finish_receive(slot, allow).transpose()
    }

    fn finish_receive(
        &mut self,
        slot: usize,
        allow: impl FnOnce(&[u8]) -> bool,
    ) -> io::Result<Option<RequestId>> {
        let active = self.0.as_mut().ok_or_else(refused)?;
        let incoming = active.incoming[slot].as_mut().ok_or_else(refused)?;
        let result = incoming.task.job.take().ok_or_else(refused)?.join();
        let (active, expires) = self.active()?;
        let mut incoming = active.incoming[slot].take().ok_or_else(refused)?;
        let sequence = incoming.sequence;
        let until = incoming.until.min(expires);
        let (mut pending, id) = result.map_err(|_| refused())??;
        if incoming.acknowledging.is_some() {
            // A newer retry or a local block can arrive while READY is in flight.
            if active.latest.get(pending.proven.as_ref()) != Some(&sequence)
                || !allow(&pending.proven)
            {
                return Err(refused());
            }
            active.pending.insert(id, pending);
            return Ok(Some(id));
        }
        // Connecting alone must not consume the invitation. Only a
        // proven requester presenting the correct code spends an attempt.
        active.remaining = active.remaining.checked_sub(1).ok_or_else(refused)?;
        if pending.proven == active.profile.certificate
            || !allow(&pending.proven)
            || active.pending.contains_key(&id)
            || active
                .latest
                .get(pending.proven.as_ref())
                .is_some_and(|latest| *latest >= sequence)
        {
            return Err(refused());
        }
        // Never carry an old decision over to the replacement connection.
        let previous = active.latest.insert(pending.proven.to_vec(), sequence);
        incoming.replaces = active
            .pending
            .iter()
            .find_map(|(&prior, other)| (other.proven == pending.proven).then_some(prior));
        if let Some(prior) = incoming.replaces {
            active.pending.remove(&prior);
        } else if let Some(earlier) = active
            .incoming
            .iter_mut()
            .flatten()
            .find(|other| Some(other.sequence) == previous)
        {
            // A retry can overtake a READY write on the other relay. Only the
            // newest attempt keeps the original row visible until publication.
            incoming.replaces = earlier.replaces.take();
        }
        let reserved = active
            .incoming
            .iter()
            .flatten()
            .filter(|i| active.latest.values().any(|&n| n == i.sequence))
            .filter_map(|i| i.acknowledging);
        if reserved.clone().any(|other| other == id)
            || active.pending.len() + reserved.count() >= MAX_PENDING
        {
            return Err(refused());
        }
        // Keep the same slot, interrupt handle and deadline through the write.
        incoming.acknowledging = Some(id);
        incoming.task.job = Some(std::thread::Builder::new().spawn(move || {
            pending.link.write(&[READY], until)?;
            Ok((pending, id))
        })?);
        active.incoming[slot] = Some(incoming);
        Ok(None)
    }

    /// A retry has invalidated this ID but has yet to finish its reply.
    /// The UI can replace the row in one update. No decision can use the old ID.
    pub fn replacing(&self, id: RequestId) -> bool {
        self.0.as_ref().is_some_and(|active| {
            active
                .incoming
                .iter()
                .flatten()
                .any(|entry| entry.replaces == Some(id))
        })
    }

    pub fn pending(&mut self) -> Vec<RequestId> {
        self.active()
            .map(|(active, _)| active.pending.keys().copied().collect())
            .unwrap_or_default()
    }

    /// The public key has proved possession. A name alone never authorizes approval.
    pub fn requester(&self, id: RequestId) -> Option<(&str, &[u8])> {
        let request = self.0.as_ref()?.pending.get(&id)?;
        Some((&request.name, request.proven.as_ref()))
    }

    /// Interrupt only this stream during approval. Drop the handle before
    /// handing off the contact. Interruption cannot retract a sent decision.
    pub fn interrupter(&self, id: RequestId) -> io::Result<Box<dyn FnOnce() + Send>> {
        self.0
            .as_ref()
            .and_then(|a| a.pending.get(&id))
            .ok_or_else(refused)?
            .link
            .interrupter()
    }

    /// Close an already acknowledged request without sending a decision.
    pub fn dismiss(&mut self, id: RequestId) {
        if let Some(active) = &mut self.0 {
            active.pending.remove(&id);
        }
    }

    /// Decline this request. A code can handle up to 32 authenticated attempts
    /// over its lifetime, with at most eight requests pending at once.
    pub fn decline(&mut self, id: RequestId, deadline: Instant) -> io::Result<()> {
        let (active, expires) = self.active()?;
        let mut pending = active.pending.remove(&id).ok_or_else(refused)?;
        pending.link.write(
            &[DECLINED],
            deadline.min(expires).min(Instant::now() + REQUEST_TIMEOUT),
        )
    }

    /// Remove the request immediately. A peer that stops reading must not delay
    /// the invitation owner's other conversations. Notification is best effort.
    pub fn begin_decline(&mut self, id: RequestId, deadline: Instant) -> io::Result<()> {
        let (active, expires) = self.active()?;
        let mut pending = active.pending.remove(&id).ok_or_else(refused)?;
        if active.declines.len() >= MAX_PENDING {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let until = deadline.min(expires).min(Instant::now() + REQUEST_TIMEOUT);
        let cancel = Some(pending.link.interrupter()?);
        let job =
            std::thread::Builder::new().spawn(move || pending.link.write(&[DECLINED], until))?;
        active.declines.push(Task {
            cancel,
            job: Some(job),
        });
        Ok(())
    }

    /// Consume the selected request and retire the code before any disclosure.
    /// An interrupted approval requires a fresh invitation.
    pub fn approve(&mut self, id: RequestId, deadline: Instant) -> io::Result<Contact> {
        self.approve_pending(id, deadline)?.ok_or_else(refused)
    }

    /// As with approve, but return None if the request disappeared before
    /// approval could start. No approval bytes were sent in that case.
    pub fn approve_pending(
        &mut self,
        id: RequestId,
        deadline: Instant,
    ) -> io::Result<Option<Contact>> {
        let Ok((active, expires)) = self.active() else {
            return Ok(None);
        };
        if deadline <= Instant::now() {
            return Err(timeout());
        }
        let Some(mut pending) = active.pending.remove(&id) else {
            return Ok(None);
        };
        let active = self.0.take().ok_or_else(refused)?;
        drop(active.pending);
        drop(active.incoming);
        drop(active.key);
        let until = deadline.min(expires).min(Instant::now() + REQUEST_TIMEOUT);
        pending.link.write(&[APPROVED], until)?;
        send_cert(&mut pending.link, &active.profile.certificate, until)?;
        if active.profile.is_raw() {
            send_name(&mut pending.link, &active.profile.name, until)?;
        }
        Contact::confirm(
            pending.link,
            Role::Server,
            active.profile,
            pending.proven,
            pending.name,
            &active.code,
            until,
        )
        .map(Some)
    }
}

/// In-memory contact bound to both authenticated profile certificates.
/// Only a separate comparison may mark it independently verified.
pub struct Contact {
    profile: Identity,
    expected: CertificateDer<'static>,
    peer: PeerId,
    comparison: tls::Comparison,
    name: String,
    approved: Option<Link>,
    role: Role,
    verified: bool,
}

impl Contact {
    fn confirm(
        mut link: Link,
        role: Role,
        profile: Identity,
        expected: CertificateDer<'static>,
        name: String,
        code: &Code,
        deadline: Instant,
    ) -> io::Result<Self> {
        let mut id = [0; 16];
        rand::fill(&mut id).map_err(|_| refused())?;
        let comparison = link.confirm(role, &profile, &expected, &code.0, deadline)?;
        Ok(Self {
            approved: profile.is_raw().then_some(link),
            role,
            name,
            profile,
            expected,
            peer: PeerId(u128::from_be_bytes(id)),
            comparison,
            verified: false,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn public_key(&self) -> &[u8] {
        self.expected.as_ref()
    }

    /// Store these values only in protected local contact storage. The UI
    /// sees the first value, never the expected reply or rendezvous secret.
    pub fn contact_secrets(&self) -> (&[u8; 32], &[u8; 32], &[u8; 32]) {
        (
            &self.comparison.local,
            &self.comparison.remote,
            &self.comparison.rendezvous,
        )
    }

    /// Interrupt the stream during the readiness exchange. Drop the handle
    /// before publishing a successful session so it cannot close the chat.
    pub fn interrupter(&self) -> io::Result<Box<dyn FnOnce() + Send>> {
        self.approved.as_ref().ok_or_else(refused)?.interrupter()
    }

    /// Called only after saving the contact and checking its pinned identity.
    /// Both peers signal persistence before any chat frame can be sent.
    pub fn start_chat(mut self, peer: PeerId, deadline: Instant) -> io::Result<Session> {
        let link = self.approved.take().ok_or_else(refused)?;
        Session::ready(link, self.role, peer, deadline)
    }

    /// Start a chat after both profiles have approved and staged the contact.
    /// Only a mutually confirmed relay session may offer a different path.
    /// After READY, a lost session returns Ok(None). The caller must activate
    /// the saved friendship whether or not a connection remains available.
    pub fn start_routed<S: crate::RelayStream>(
        mut self,
        peer: PeerId,
        deadline: Instant,
        prepare: impl FnOnce(&mut crate::Rendezvous<'_>) -> io::Result<Option<S>>,
    ) -> io::Result<Option<Session>> {
        let link = self.approved.take().ok_or_else(refused)?;
        let session = Session::ready(link, self.role, peer, deadline)?;
        let saved = crate::SavedPeer {
            peer,
            public_key: self.expected.as_ref(),
            rendezvous: &self.comparison.rendezvous,
        };
        Ok(session
            .negotiate(
                self.role,
                &self.profile,
                saved,
                Instant::now() + crate::RELAY_RECONNECT_TIMEOUT,
                prepare,
            )
            .ok())
    }

    pub fn peer(&self) -> PeerId {
        self.peer
    }

    pub fn comparison(&self) -> String {
        hex(&self.comparison.local)
    }

    /// Compare the full value obtained from the other person independently.
    /// A mismatch clears any earlier verification.
    pub fn verify(&mut self, other: &str) -> bool {
        let matches = other.len() == 64
            && verify_slices_are_equal(other.as_bytes(), hex(&self.comparison.remote).as_bytes())
                .is_ok();
        self.verified = matches;
        matches
    }

    pub fn is_verified(&self) -> bool {
        self.verified
    }

    /// Open a fresh chat using a prearranged certificate pair. Saved raw
    /// profiles require the rendezvous secret and [Session::reconnect].
    pub fn open(&self, stream: TcpStream, role: Role, deadline: Instant) -> io::Result<Session> {
        Session::open(
            stream,
            role,
            &self.profile,
            self.peer,
            &self.expected,
            deadline,
        )
    }
}

impl Session {
    pub(super) fn ready(
        mut link: Link,
        role: Role,
        peer: PeerId,
        deadline: Instant,
    ) -> io::Result<Self> {
        // The client must finish reading the final nested TLS record
        // before the server switches the outer stream to chat frames.
        const READY: &[u8; 14] = b"damson-ready/3";
        if matches!(role, Role::Client) {
            link.write(READY, deadline)?;
        }
        let mut marker = [0; 14];
        link.read(deadline, |r| r.read_exact(&mut marker))?;
        if marker != *READY {
            return Err(refused());
        }
        if matches!(role, Role::Server) {
            link.write(READY, deadline)?;
        }
        Ok(Self {
            link: Some(link),
            pending: crate::Pending::new(peer),
            decoder: Default::default(),
            files: Some(crate::files::Files::default()),
            calls: Some(crate::voice::Calls::new(role)),
            status: Default::default(),
            others: Default::default(),
        })
    }
}

#[cfg(test)]
mod relay_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{profile, streams};

    #[test]
    fn cancel_interrupts_a_silent_handshake_before_any_request_is_acknowledged() -> io::Result<()> {
        use std::io::Read;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut invite = Invitation::create(&profile("One"), &listener)?;
        let code = Code::parse(&invite.code()?)?;
        let mut attempt = code.begin_request(&profile("Two"), Instant::now() + REQUEST_TIMEOUT)?;
        let (mut socket, _) = listener.accept()?;
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        // Wait until the client sent its TLS greeting, then withhold a reply.
        socket.read_exact(&mut [0u8; 1])?;
        assert!(attempt.poll().is_none());
        attempt.cancel();
        attempt.cancel();
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(result) = attempt.poll() {
                assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::Interrupted));
                break;
            }
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(attempt.poll().is_none());
        assert!(invite.pending().is_empty());
        assert!(invite.is_active());
        Ok(())
    }

    fn acknowledged() -> io::Result<(Invitation, Opening, Waiting, Instant)> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut invite = Invitation::create(&profile("One"), &listener)?;
        let code = Code::parse(&invite.code()?)?;
        let until = Instant::now() + REQUEST_TIMEOUT;
        let mut opening = code.begin_request(&profile("Two"), until)?;
        let id = invite.receive(listener.accept()?.0, until)?;
        let waiting = loop {
            if let Some(waiting) = opening.poll() {
                break waiting?;
            }
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(2));
        };
        assert!(waiting.id() == id);
        Ok((invite, opening, waiting, until))
    }

    fn stop_blocked<T>(
        job: std::thread::JoinHandle<io::Result<T>>,
        stop: Box<dyn FnOnce() + Send>,
        deadline: Instant,
    ) -> io::Error {
        assert!(!job.is_finished());
        let limit = Instant::now() + Duration::from_secs(2);
        assert!(limit < deadline);
        stop();
        let error = job.join().unwrap().err().expect("pairing completed");
        assert!(Instant::now() < limit, "operation waited for its deadline");
        assert_ne!(error.kind(), io::ErrorKind::TimedOut);
        error
    }

    #[test]
    fn interrupting_an_unanswered_decision_leaves_the_code_available() -> io::Result<()> {
        let (mut invite, _opening, waiting, until) = acknowledged()?;
        let id = waiting.id();
        let stop = waiting.interrupter()?;
        let (ready, started) = std::sync::mpsc::sync_channel(1);
        let job = std::thread::spawn(move || {
            ready.send(()).unwrap();
            waiting.decision(until)
        });
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let error = stop_blocked(job, stop, until);
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        while invite.pending().contains(&id) {
            assert!(Instant::now() < until);
            std::thread::yield_now();
        }
        assert!(invite.code().is_ok());
        Ok(())
    }

    #[test]
    fn interrupting_approval_after_disclosure_consumes_the_code() -> io::Result<()> {
        let (mut invite, _opening, mut waiting, until) = acknowledged()?;
        let id = waiting.id();
        let stop = invite.interrupter(id)?;
        let job = std::thread::spawn(move || {
            let result = invite.approve(id, until);
            assert!(!invite.is_active());
            result
        });
        // The approval is readable, but the requester has not confirmed it.
        assert!(waiting.link.wait_readable(until)?);
        stop_blocked(job, stop, until);
        let error = waiting.decision(until).err().expect("unconfirmed contact");
        assert_ne!(error.kind(), io::ErrorKind::ConnectionAborted);
        Ok(())
    }

    #[test]
    fn interrupting_readiness_cannot_publish_a_chat() -> io::Result<()> {
        let (mut invite, _opening, waiting, until) = acknowledged()?;
        let id = waiting.id();
        // Releasing unused handles must leave the approved stream intact.
        drop(waiting.interrupter()?);
        drop(invite.interrupter(id)?);
        let caller = std::thread::spawn(move || waiting.decision(until));
        let mut host = invite.approve(id, until)?;
        let guest = caller.join().unwrap()?.unwrap();
        drop(host.interrupter()?);
        let stop = guest.interrupter()?;
        let job = std::thread::spawn(move || guest.start_chat(PeerId(1), until));
        // Withhold the host's persistence marker until the caller cancels.
        assert!(host.approved.as_mut().unwrap().wait_readable(until)?);
        stop_blocked(job, stop, until);
        Ok(())
    }

    #[test]
    fn stopping_a_pending_request_leaves_the_code_available() -> io::Result<()> {
        let (mut invite, _opening, waiting, until) = acknowledged()?;
        let id = waiting.id();
        assert!(invite.pending().contains(&id));
        drop(waiting);
        while !invite.pending().is_empty() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(invite.approve_pending(id, until)?.is_none());
        assert!(invite.code().is_ok());
        Ok(())
    }

    #[test]
    fn cancellation_cannot_interrupt_a_handed_off_request() -> io::Result<()> {
        let (mut invite, mut opening, waiting, until) = acknowledged()?;
        let id = waiting.id();
        opening.cancel();
        assert!(opening.poll().is_none());
        invite.decline(id, until)?;
        assert!(waiting.decision(until)?.is_none());
        Ok(())
    }

    #[test]
    fn dropping_an_unread_approval_cannot_complete_the_handshake() -> io::Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut invite = Invitation::create(&profile("One"), &listener)?;
        let code = Code::parse(&invite.code()?)?;
        let until = Instant::now() + REQUEST_TIMEOUT;
        let caller = std::thread::spawn(move || code.send_request(&profile("Two"), until));
        let id = invite.receive(listener.accept()?.0, until)?;
        let mut waiting = caller.join().unwrap()?;
        let approval = std::thread::spawn(move || {
            let result = invite.approve(id, until);
            assert!(!invite.is_active());
            result
        });
        while !waiting.ready() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(2));
        }
        // The listener has sent its decision. The caller cancels without
        // taking it, so the listener must not return a confirmed contact.
        drop(waiting);
        assert!(approval.join().unwrap().is_err());
        Ok(())
    }

    #[test]
    fn named_profiles_require_mutual_approval_and_persistence() -> io::Result<()> {
        let local = profile("North");
        let remote = profile("South");
        let expected = remote.public_key().to_vec();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut invite = Invitation::create(&local, &listener)?;
        let text = invite.code()?;
        assert_eq!(text.len(), 134);
        assert!(text.starts_with("07"));
        assert!(Code::parse(&format!("05{}", &text[2..])).is_err());
        assert!(Code::parse(&format!("02{}", &text[2..])).is_err());
        let code = Code::parse(&text)?;
        let deadline = Instant::now() + Duration::from_secs(8);
        let join = std::thread::spawn(move || -> io::Result<_> {
            let contact = code
                .send_request(&remote, deadline)?
                .decision(deadline)?
                .ok_or_else(refused)?;
            assert_eq!(contact.name(), "North");
            let (own, other, route) = contact.contact_secrets();
            let saved = (*own, *other, *route);
            let session = contact.start_chat(PeerId(1), deadline)?;
            assert_eq!(session.finish().count(), 0);
            Ok(saved)
        });
        let id = invite.receive(listener.accept()?.0, deadline)?;
        let (name, credential) = invite.requester(id).unwrap();
        assert_eq!(name, "South");
        assert!(expected == credential);
        let contact = invite.approve(id, deadline)?;
        assert!(!invite.is_active());
        let stop = contact.interrupter()?;
        assert_eq!(contact.name(), "South");
        let (own, other, route) = contact.contact_secrets();
        let saved = (*other, *own, *route);
        let session = contact.start_chat(PeerId(2), deadline)?;
        drop(stop);
        assert!(saved == join.join().unwrap()?);
        assert_eq!(session.finish().count(), 0);
        Ok(())
    }

    #[test]
    fn declining_exposes_only_the_temporary_listener_key() -> io::Result<()> {
        let local = profile("North");
        let remote = profile("South");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut previous = None;
        for _ in 0..2 {
            let mut invite = Invitation::create(&local, &listener)?;
            let code = Code::parse(&invite.code()?)?;
            let until = Instant::now() + Duration::from_secs(5);
            let caller = remote.clone();
            let join = std::thread::spawn(move || -> io::Result<_> {
                let waiting = code.send_request(&caller, until)?;
                let presented = waiting.link.requester()?;
                assert!(waiting.decision(until)?.is_none());
                Ok(presented)
            });
            let id = invite.receive(listener.accept()?.0, until)?;
            let (name, public) = invite.requester(id).unwrap();
            assert!(name == remote.name && public == remote.public_key());
            invite.decline(id, until)?;
            let key = join.join().unwrap()?;
            assert!(key.as_ref() != local.public_key());
            assert!(previous.as_ref() != Some(&key));
            previous = Some(key);
        }
        Ok(())
    }

    #[test]
    fn saved_profiles_reconnect_after_the_invitation_is_gone() -> io::Result<()> {
        let local = profile("North");
        let remote = profile("South");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut invite = Invitation::create(&local, &listener)?;
        let code = Code::parse(&invite.code()?)?;
        let until = Instant::now() + Duration::from_secs(8);
        let remote_identity = remote.clone();
        let other = std::thread::spawn(move || -> io::Result<_> {
            let contact = code
                .send_request(&remote_identity, until)?
                .decision(until)?
                .ok_or_else(refused)?;
            let record = (
                contact.peer(),
                contact.public_key().to_vec(),
                *contact.contact_secrets().2,
            );
            drop(contact.start_chat(record.0, until)?);
            Ok(record)
        });
        let id = invite.receive(listener.accept()?.0, until)?;
        let contact = invite.approve(id, until)?;
        let saved = (
            contact.peer(),
            contact.public_key().to_vec(),
            *contact.contact_secrets().2,
        );
        drop(contact.start_chat(saved.0, until)?);
        let received = other.join().unwrap()?;
        drop(invite);
        drop(listener);

        for (a, b) in [(Role::Server, Role::Client), (Role::Client, Role::Server)] {
            let (left, right) = streams()?;
            std::thread::scope(|scope| -> io::Result<()> {
                let join = scope.spawn(|| {
                    Session::reconnect(
                        right,
                        b,
                        &remote,
                        received.0,
                        &received.1,
                        &received.2,
                        until,
                    )
                });
                let session =
                    Session::reconnect(left, a, &local, saved.0, &saved.1, &saved.2, until)?;
                let peer = join.join().unwrap()?;
                assert!(session.pending.peer == saved.0 && peer.pending.peer == received.0);
                assert_eq!(session.finish().count(), 0);
                assert_eq!(peer.finish().count(), 0);
                Ok(())
            })?;
        }
        Ok(())
    }

    #[test]
    fn reconnect_rejects_replaced_profiles_and_unrelated_routes() -> io::Result<()> {
        let a = profile("North");
        let b = profile("South");
        let replaced_a = profile("North");
        let replaced_b = profile("South");
        let mut route = [0; 32];
        rand::fill(&mut route).unwrap();
        let mut other = route;
        other[0] ^= 1;
        for (server, client, secret) in [
            (&replaced_a, &b, &route),
            (&a, &replaced_b, &route),
            (&a, &b, &other),
        ] {
            let (left, right) = streams()?;
            let until = Instant::now() + Duration::from_secs(3);
            std::thread::scope(|scope| {
                let join = scope.spawn(|| {
                    Session::reconnect(
                        right,
                        Role::Client,
                        client,
                        PeerId(1),
                        a.public_key(),
                        secret,
                        until,
                    )
                });
                let res = Session::reconnect(
                    left,
                    Role::Server,
                    server,
                    PeerId(2),
                    b.public_key(),
                    &route,
                    until,
                );
                assert!(res.is_err());
                assert_eq!(
                    join.join().unwrap().err().unwrap().kind(),
                    io::ErrorKind::PermissionDenied
                );
            });
        }
        Ok(())
    }

    #[test]
    fn failed_reconnect_does_not_send_profile_data() -> io::Result<()> {
        use std::io::{Read, Write};
        let local = profile("North");
        let expected = profile("South");
        let mut route = [0; 32];
        rand::fill(&mut route).unwrap();
        for silent in [false, true] {
            let (stream, mut observer) = streams()?;
            observer.set_read_timeout(Some(Duration::from_secs(2)))?;
            if !silent {
                observer.write_all(&[0; 60])?;
            }
            let until = Instant::now() + Duration::from_millis(150);
            let result = Session::reconnect(
                stream,
                Role::Client,
                &local,
                PeerId(1),
                expected.public_key(),
                &route,
                until,
            );
            let kind = if silent {
                io::ErrorKind::TimedOut
            } else {
                io::ErrorKind::PermissionDenied
            };
            assert_eq!(result.err().unwrap().kind(), kind);
            assert_eq!(observer.read(&mut [0])?, 0);
        }
        Ok(())
    }

    #[test]
    fn approval_alone_cannot_start_a_chat() -> io::Result<()> {
        for missing_client in [true, false] {
            let local = profile("North");
            let remote = profile("South");
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let mut invite = Invitation::create(&local, &listener)?;
            let code = Code::parse(&invite.code()?)?;
            let deadline = Instant::now() + Duration::from_secs(5);
            let join = std::thread::spawn(move || -> io::Result<()> {
                let contact = code
                    .send_request(&remote, deadline)?
                    .decision(deadline)?
                    .ok_or_else(refused)?;
                if !missing_client {
                    assert!(contact.start_chat(PeerId(1), deadline).is_err());
                }
                Ok(())
            });
            let id = invite.receive(listener.accept()?.0, deadline)?;
            let contact = invite.approve(id, deadline)?;
            assert!(!invite.is_active());
            if missing_client {
                assert!(contact.start_chat(PeerId(2), deadline).is_err());
            } else {
                drop(contact);
            }
            join.join().unwrap()?;
        }
        Ok(())
    }

    #[test]
    fn silent_callers_cannot_block_revocation_or_consume_the_invitation() -> io::Result<()> {
        let local = profile("North");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut invite = Invitation::create(&local, &listener)?;
        let peer = TcpStream::connect(listener.local_addr()?)?;
        let until = Instant::now() + Duration::from_secs(5);
        invite.begin_receive(listener.accept()?.0, until)?;
        assert!(invite.poll_receive().is_none());
        invite.revoke();
        assert!(!invite.is_active());
        drop(peer);
        let mut invite = Invitation::create(&local, &listener)?;
        for _ in 0..MAX_ATTEMPTS {
            let peer = TcpStream::connect(listener.local_addr()?)?;
            let socket = listener.accept()?.0;
            drop(peer);
            assert!(invite.receive(socket, until).is_err());
        }
        let mut wrong = Code::parse(&invite.code()?)?;
        *wrong.0.last_mut().unwrap() ^= 1;
        let denied =
            std::thread::spawn(move || wrong.send_request(&profile("South"), until).is_err());
        assert!(invite.receive(listener.accept()?.0, until).is_err());
        assert!(denied.join().unwrap());
        assert!(invite.is_active());
        assert_eq!(invite.0.as_ref().unwrap().remaining, MAX_ATTEMPTS);
        invite.0.as_mut().unwrap().remaining = 1;
        let code = Code::parse(&invite.code()?)?;
        let requester = std::thread::spawn(move || {
            code.send_request(&profile("South"), until)?.decision(until)
        });
        let id = invite.receive(listener.accept()?.0, until)?;
        invite.decline(id, until)?;
        assert!(requester.join().unwrap()?.is_none());
        assert!(!invite.is_active());
        Ok(())
    }

    #[test]
    fn reject_ambiguous_names() {
        for name in ["", "  ", " x", "x\n", "a\u{202e}b", "\u{200b}"] {
            assert!(!valid_name(name))
        }
        assert!(!valid_name(&"a".repeat(33)));
        assert!(!valid_name("a\u{200c}b"));
        assert!(!valid_name("a\u{200d}b"));
        assert!(valid_name("Player 1"));
    }

    #[test]
    fn only_accept_complete_canonical_codes() {
        let first = Code::new(12345, [7; 32]).unwrap();
        let second = Code::new(12345, [7; 32]).unwrap();
        let encoded = hex(&first.0);
        let parsed = Code::parse(&encoded).unwrap();
        assert_eq!(parsed.port(), 12345);
        assert!(first.0 == parsed.0 && first.0 != second.0);
        for bad in [
            String::new(),
            "0".repeat(134),
            "F".repeat(134),
            "g".repeat(134),
            format!("{} ", &encoded[1..]),
            format!("{}\u{00a0}", &encoded[2..]),
            format!("{encoded}0"),
            encoded[1..].into(),
        ] {
            assert!(Code::parse(&bad).is_err());
        }
    }

    #[test]
    fn expire_at_fifteen_minutes_on_either_clock() {
        let now = Instant::now();
        let wall = SystemTime::now();
        let lifetime = || Expiry::new(now, wall);
        let boundary = Duration::from_secs(900);
        let tick = Duration::from_millis(1);
        assert_eq!(
            lifetime().remaining_at(now + boundary - tick, wall + boundary - tick),
            Some(tick)
        );
        for elapsed in [boundary, boundary + tick] {
            assert_eq!(lifetime().remaining_at(now + elapsed, wall), None);
            assert_eq!(lifetime().remaining_at(now, wall + elapsed), None);
        }
        assert_eq!(lifetime().remaining_at(now, wall - tick), None);
    }

    #[test]
    fn sleep_and_active_intervals_both_count_toward_expiry() {
        let now = Instant::now();
        let wall = SystemTime::now();
        let mut clock = Expiry::new(now, wall);
        let minute = Duration::from_secs(60);
        assert_eq!(
            clock.remaining_at(now, wall + 10 * minute),
            Some(5 * minute)
        );
        assert_eq!(
            clock.remaining_at(now + minute, wall + 10 * minute),
            Some(4 * minute)
        );
        assert_eq!(clock.remaining_at(now + minute, wall + 9 * minute), None);
    }

    #[test]
    fn reject_invalid_sizes_before_reading_the_certificate() {
        for n in [0_u16, MAX_CERT as u16 + 1, u16::MAX] {
            let [high, low] = n.to_be_bytes();
            let input = [high, low, 0];
            let mut reader = &input[..];
            assert!(
                matches!(parse_cert(&mut reader),Err(e) if e.kind()==io::ErrorKind::InvalidData)
            );
            assert_eq!(reader, &[0]);
        }
        let mut truncated = &[0_u8, 2, 1][..];
        assert!(
            matches!(parse_cert(&mut truncated),Err(e) if e.kind()==io::ErrorKind::UnexpectedEof)
        );
    }

    #[test]
    fn new_invitations_rotate_both_pin_and_secret() {
        let a = InvitationKey::generate().unwrap();
        let b = InvitationKey::generate().unwrap();
        let first = Code::new(12345, a.pin).unwrap();
        let second = Code::new(12345, b.pin).unwrap();
        assert!(a.pin != b.pin);
        assert!(first.0[35..] != second.0[35..]);
        let mut wrong = first.0;
        wrong[0] = PROFILE_VERSION + 1;
        assert!(Code::parse(&hex(&wrong)).is_err());
        wrong[0] = 1;
        wrong[1..3].fill(0);
        assert!(Code::parse(&hex(&wrong)).is_err());
    }
}
