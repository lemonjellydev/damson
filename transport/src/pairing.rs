//! Temporary invitations for two synthetic profiles on one computer.
//!
//! Parsing a code does no I/O. Only an explicit send starts a request. Run
//! network operations on a worker and never log codes or comparison values.
//! Treat pending requests as unverified. A forwarded code can reach anyone.

use crate::{
    CertificateDer, Identity, Role, Session,
    tls::{self, InvitationKey, Link},
};
use aws_lc_rs::{constant_time::verify_slices_are_equal, rand};
use damson_core::PeerId;
use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant, SystemTime};

const LIFETIME: Duration = Duration::from_secs(15 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PENDING: usize = 8;
const MAX_ATTEMPTS: usize = 32;
pub(crate) const MAX_CERT: usize = 16 * 1024;
const READY: u8 = 1;
const DECLINED: u8 = 2;
const APPROVED: u8 = 3;

// Format version, loopback port, SHA-256 pin of the fresh invitation key, random secret.
const VERSION: u8 = 1;
const SIZE: usize = 1 + 2 + 32 + 32;
pub struct Code([u8; SIZE]);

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

impl Code {
    fn new(port: u16, pin: [u8; 32]) -> io::Result<Self> {
        let mut bytes = [0; SIZE];
        bytes[0] = VERSION;
        bytes[1..3].copy_from_slice(&port.to_be_bytes());
        bytes[3..35].copy_from_slice(&pin);
        rand::fill(&mut bytes[35..]).map_err(|_| refused())?;
        Ok(Self(bytes))
    }

    /// Accept only the complete code emitted by this version. Drop it to decline.
    pub fn parse(text: &str) -> io::Result<Self> {
        if text.len() != 2 * SIZE
            || !text
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(invalid());
        }
        let mut bytes = [0; SIZE];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).map_err(|_| invalid())?;
        }
        let code = Self(bytes);
        if code.0[0] != VERSION || code.port() == 0 {
            return Err(invalid());
        }
        Ok(code)
    }

    fn port(&self) -> u16 {
        u16::from_be_bytes([self.0[1], self.0[2]])
    }

    /// Contact only the pinned invitation listener. Sending discloses this
    /// profile's public certificate to the inviter, even if they later decline.
    pub fn send_request(self, profile: &Identity, deadline: Instant) -> io::Result<Waiting> {
        if !(1..=MAX_CERT).contains(&profile.certificate.len()) {
            return Err(invalid());
        }
        let until = deadline.min(Instant::now() + REQUEST_TIMEOUT);
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port()));
        let stream = TcpStream::connect_timeout(
            &address,
            until
                .checked_duration_since(Instant::now())
                .ok_or_else(timeout)?,
        )?;
        let pin = self.0[3..35].try_into().map_err(|_| invalid())?;
        let mut link = tls::connect(stream, pin, profile, until)?;
        link.write(&self.0, until)?;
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
    pub fn id(&self) -> RequestId {
        self.request
    }

    /// Start waiting immediately. Approval allows five seconds for mutual
    /// confirmation, capped by the remaining invitation lifetime.
    /// None means an explicit decline. A broken connection leaves the
    /// outcome uncertain. Never infer a friendship from a lost reply.
    pub fn decision(mut self, deadline: Instant) -> io::Result<Option<Contact>> {
        let deadline = deadline.min(self.deadline);
        match status(&mut self.link, deadline)? {
            DECLINED => return Ok(None),
            APPROVED => {}
            _ => return Err(invalid()),
        }
        let until = deadline.min(Instant::now() + REQUEST_TIMEOUT);
        let expected = self.link.read(until, parse_cert)?;
        Contact::confirm(
            self.link,
            Role::Client,
            self.profile,
            expected,
            &self.code,
            until,
        )
        .map(Some)
    }
}

struct Pending {
    link: Link,
    proven: CertificateDer<'static>,
}

struct Active {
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
        let code = Code::new(address.port(), key.pin)?;
        Ok(Self(Some(Active {
            profile: profile.clone(),
            key,
            code,
            pending: HashMap::new(),
            remaining: MAX_ATTEMPTS,
            expires: Expiry::new(Instant::now(), SystemTime::now()),
        })))
    }

    fn active(&mut self) -> io::Result<(&mut Active, Instant)> {
        let now = Instant::now();
        let active = self.0.as_mut().ok_or_else(refused)?;
        active.pending.retain(|_, pending| pending.link.waiting());
        if active.remaining == 0 && active.pending.is_empty() {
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
        let (active, expires) = self.active()?;
        if stream.local_addr()? != SocketAddr::from((Ipv4Addr::LOCALHOST, active.code.port()))
            || !stream.peer_addr()?.ip().is_loopback()
        {
            return Err(refused());
        }
        if active.pending.len() >= MAX_PENDING || active.remaining == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let until = deadline.min(expires).min(Instant::now() + REQUEST_TIMEOUT);
        let mut link = active.key.accept(stream, until)?;
        active.remaining -= 1;
        let mut code = [0; SIZE];
        link.read(until, |r| r.read_exact(&mut code))?;
        verify_slices_are_equal(&code, &active.code.0).map_err(|_| refused())?;
        let proven = link.requester()?;
        let id = RequestId(link.request_id()?);
        if active
            .expires
            .remaining_at(Instant::now(), SystemTime::now())
            .is_none()
        {
            self.revoke();
            return Err(timeout());
        }
        if proven == active.profile.certificate || active.pending.contains_key(&id) {
            return Err(refused());
        }
        link.write(&[READY], until)?;
        active.pending.insert(id, Pending { link, proven });
        Ok(id)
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

    /// Consume the selected request and retire the code before any disclosure.
    /// An interrupted approval requires a fresh invitation.
    pub fn approve(&mut self, id: RequestId, deadline: Instant) -> io::Result<Contact> {
        let (active, expires) = self.active()?;
        if deadline <= Instant::now() {
            return Err(timeout());
        }
        let mut pending = active.pending.remove(&id).ok_or_else(refused)?;
        let active = self.0.take().ok_or_else(refused)?;
        drop(active.pending);
        drop(active.key);
        let until = deadline.min(expires).min(Instant::now() + REQUEST_TIMEOUT);
        pending.link.write(&[APPROVED], until)?;
        send_cert(&mut pending.link, &active.profile.certificate, until)?;
        Contact::confirm(
            pending.link,
            Role::Server,
            active.profile,
            pending.proven,
            &active.code,
            until,
        )
    }
}

/// In-memory contact bound to both authenticated profile certificates.
/// Only a separate comparison may mark it independently verified.
pub struct Contact {
    profile: Identity,
    expected: CertificateDer<'static>,
    peer: PeerId,
    comparison: tls::Comparison,
    verified: bool,
}

impl Contact {
    fn confirm(
        link: Link,
        role: Role,
        profile: Identity,
        expected: CertificateDer<'static>,
        code: &Code,
        deadline: Instant,
    ) -> io::Result<Self> {
        let mut id = [0; 16];
        rand::fill(&mut id).map_err(|_| refused())?;
        let comparison = link.confirm(role, &profile, &expected, &code.0, deadline)?;
        Ok(Self {
            profile,
            expected,
            peer: PeerId(u128::from_be_bytes(id)),
            comparison,
            verified: false,
        })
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

    /// Open a fresh chat using only this pair's established credentials.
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

#[cfg(test)]
mod tests {
    use super::*;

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
        wrong[0] = 2;
        assert!(Code::parse(&hex(&wrong)).is_err());
        wrong[0] = 1;
        wrong[1..3].fill(0);
        assert!(Code::parse(&hex(&wrong)).is_err());
    }
}
