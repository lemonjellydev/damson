//! Full TLS handshakes for pairing and chat.

mod introduction;
pub(super) use introduction::{Comparison, InvitationKey, connect};

use crate::stream::Wire;
use rustls::client::Resumption;
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms, aws_lc_rs};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::{NoServerSessionStorage, WebPkiClientVerifier};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::{
    ClientConfig, ClientConnection, Connection, HandshakeKind, NamedGroup, ProtocolVersion,
    RootCertStore, ServerConfig, ServerConnection, SignatureScheme, Stream,
};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

const PROTOCOL: &[u8] = b"damson/1";
const NAME: &str = "damson.invalid";
const SIGNATURE: SignatureScheme = SignatureScheme::ML_DSA_65;
// The client's TLS handshake can finish before the server decides whether
// to accept its certificate. Require this encrypted byte before sending data.
const ACCEPTED: [u8; 1] = [1];

#[derive(Clone, Copy)]
pub enum Role {
    Client,
    Server,
}

/// Profile credentials stay behind a temporary invitation listener.
/// Prearranged certificate sessions are for temporary test identities only.
#[derive(Clone)]
pub struct Identity {
    key: Arc<dyn rustls::client::ResolvesClientCert>,
    server: Arc<dyn rustls::server::ResolvesServerCert>,
    raw: bool,
    pub(crate) name: String,
    pub(super) certificate: CertificateDer<'static>,
}

fn refused() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

fn provider() -> io::Result<Arc<CryptoProvider>> {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![aws_lc_rs::kx_group::X25519MLKEM768];
    provider.cipher_suites = vec![aws_lc_rs::cipher_suite::TLS13_AES_256_GCM_SHA384];
    let entry = provider
        .signature_verification_algorithms
        .mapping
        .iter()
        .find(|(scheme, _)| *scheme == SIGNATURE)
        .ok_or_else(refused)?;
    provider.signature_verification_algorithms = WebPkiSupportedAlgorithms {
        all: entry.1,
        mapping: std::slice::from_ref(entry),
    };
    Ok(Arc::new(provider))
}

impl Identity {
    pub(crate) fn is_raw(&self) -> bool {
        self.raw
    }

    /// Require a matching ML-DSA-65 key and certificate. Both roles use
    /// the same fixed DNS name and explicit peer trust.
    pub fn new(
        certificate: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
    ) -> io::Result<Self> {
        let provider = provider()?;
        let certified = CertifiedKey::from_der(vec![certificate.clone()], key, &provider)
            .map_err(|_| refused())?;
        certified.keys_match().map_err(|_| refused())?;
        certified
            .key
            .choose_scheme(&[SIGNATURE])
            .ok_or_else(refused)?;
        let resolver = Arc::new(SingleCertAndKey::from(certified));
        Ok(Self {
            key: resolver.clone(),
            server: resolver,
            raw: false,
            name: String::new(),
            certificate,
        })
    }

    fn connection(
        &self,
        role: Role,
        expected: &CertificateDer<'_>,
        protocol: &[u8],
    ) -> io::Result<Connection> {
        if self.certificate.as_ref() == expected.as_ref() {
            return Err(refused());
        }
        let provider = provider()?;
        if self.raw {
            return self.raw_connection(role, expected, protocol, provider);
        }
        // Trust only the expected peer's self-signed certificate. In addition
        // to normal TLS verification, check the exact leaf before use.
        let mut roots = RootCertStore::empty();
        roots
            .add(expected.clone().into_owned())
            .map_err(|_| refused())?;
        match role {
            Role::Client => {
                let config = ClientConfig::builder_with_provider(provider)
                    .with_protocol_versions(&[&rustls::version::TLS13])
                    .map_err(|_| refused())?
                    .with_root_certificates(roots)
                    .with_client_cert_resolver(self.key.clone());
                client_connection(config, protocol)
            }
            Role::Server => {
                let verifier =
                    WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                        .clear_root_hint_subjects()
                        .build()
                        .map_err(|_| refused())?;
                let config = ServerConfig::builder_with_provider(provider)
                    .with_protocol_versions(&[&rustls::version::TLS13])
                    .map_err(|_| refused())?
                    .with_client_cert_verifier(verifier)
                    .with_cert_resolver(self.server.clone());
                server_connection(config, protocol)
            }
        }
    }
}

fn client_connection(mut config: ClientConfig, protocol: &[u8]) -> io::Result<Connection> {
    config.resumption = Resumption::disabled();
    config.enable_sni = false;
    config.alpn_protocols.push(protocol.to_vec());
    let name = ServerName::try_from(NAME).map_err(|_| refused())?;
    ClientConnection::new(Arc::new(config), name)
        .map(Connection::Client)
        .map_err(|_| refused())
}
fn server_connection(mut config: ServerConfig, protocol: &[u8]) -> io::Result<Connection> {
    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    config.alpn_protocols.push(protocol.to_vec());
    ServerConnection::new(Arc::new(config))
        .map(Connection::Server)
        .map_err(|_| refused())
}

fn validate(tls: &Connection, protocol: &[u8]) -> io::Result<()> {
    if tls.is_handshaking()
        || tls.protocol_version() != Some(ProtocolVersion::TLSv1_3)
        || !matches!(
            tls.handshake_kind(),
            Some(HandshakeKind::Full | HandshakeKind::FullWithHelloRetryRequest)
        )
        || tls.negotiated_key_exchange_group().map(|g| g.name()) != Some(NamedGroup::X25519MLKEM768)
        || tls.alpn_protocol() != Some(protocol)
    {
        return Err(refused());
    }
    Ok(())
}

// rustls handles the contents and validates each record. We only need to
// know whether a read ended between records, since a complete control record
// can leave a quiet chat with no application bytes to decode.
#[derive(Default)]
struct RecordProgress {
    header: [u8; 5],
    filled: usize,
    remaining: usize,
    deadline: Option<Instant>,
}

impl RecordProgress {
    fn partial(&self) -> bool {
        self.filled != 0 || self.remaining != 0
    }

    // One socket read can finish a frame and begin a new record. Draining
    // other buffered frames must not extend that record's own deadline.
    fn deadline(&mut self, until: Instant) -> Option<Instant> {
        if !self.partial() {
            return None;
        }
        self.deadline = Some(self.deadline.map_or(until, |prior| prior.min(until)));
        self.deadline
    }

    fn observe(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            if self.remaining > 0 {
                let n = self.remaining.min(bytes.len());
                self.remaining -= n;
                bytes = &bytes[n..];
                continue;
            }
            if self.filled == 0 {
                self.deadline = None;
            }
            let n = (self.header.len() - self.filled).min(bytes.len());
            self.header[self.filled..self.filled + n].copy_from_slice(&bytes[..n]);
            self.filled += n;
            bytes = &bytes[n..];
            if self.filled == self.header.len() {
                self.remaining = u16::from_be_bytes([self.header[3], self.header[4]]) as usize;
                self.filled = 0;
            }
        }
    }
}

struct ReadyTcp<'a> {
    stream: &'a mut TcpStream,
    records: &'a mut RecordProgress,
}

impl Read for ReadyTcp<'_> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let n = self.stream.read(data)?;
        self.records.observe(&data[..n]);
        Ok(n)
    }
}

// Reset the socket timeout to the remaining budget before every operation.
// A slow trickle of partial records must not extend an absolute deadline.
struct TimedSocket {
    stream: Wire,
    records: RecordProgress,
    deadline: Instant,
}
impl TimedSocket {
    fn new(stream: impl Into<Wire>, deadline: Instant) -> io::Result<Self> {
        let stream = stream.into();
        if let Wire::Local(tcp) = &stream {
            if !tcp.local_addr()?.ip().is_loopback() || !tcp.peer_addr()?.ip().is_loopback() {
                return Err(refused());
            }
            tcp.set_nonblocking(false)?;
        }
        let socket = Self {
            stream,
            deadline,
            records: RecordProgress::default(),
        };
        socket.remaining()?;
        Ok(socket)
    }

    fn remaining(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|t| !t.is_zero())
            .ok_or_else(|| io::ErrorKind::TimedOut.into())
    }

    // A readiness check includes EOF. Never consume a partial TLS record.
    fn read_or_peek(&mut self, data: &mut [u8], peek: bool) -> io::Result<usize> {
        let read = |s: &mut TcpStream, buf: &mut [u8]| {
            if peek { s.peek(buf) } else { s.read(buf) }
        };
        loop {
            let remaining = self.remaining()?;
            let result = match &mut self.stream {
                Wire::Relay(stream) if peek => match stream.readable(Some(self.deadline)) {
                    Ok(true) => Ok(1),
                    Ok(false) => Err(io::ErrorKind::TimedOut.into()),
                    Err(error) => Err(error),
                },
                Wire::Relay(stream) => stream.read_until(data, self.deadline),
                Wire::Local(stream) => match stream.set_read_timeout(Some(remaining)) {
                    Ok(()) => read(stream, data),
                    // After a reset, macOS can reject a timeout change while
                    // encrypted records are still waiting in the receive buffer.
                    // Only try an immediate read. Never reuse an earlier timeout.
                    Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                        stream.set_nonblocking(true)?;
                        let result = read(stream, data);
                        stream.set_nonblocking(false)?;
                        result
                    }
                    Err(e) => return Err(e),
                },
            };
            match result {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => return other.map_err(normalize_timeout),
            }
        }
    }
}

fn normalize_timeout(e: io::Error) -> io::Error {
    if e.kind() == io::ErrorKind::WouldBlock {
        io::ErrorKind::TimedOut.into()
    } else {
        e
    }
}

impl Read for TimedSocket {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let n = self.read_or_peek(data, false)?;
        self.records
            .observe(data.get(..n).ok_or(io::ErrorKind::InvalidData)?);
        Ok(n)
    }
}

impl Write for TimedSocket {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        loop {
            let remaining = self.remaining()?;
            let result = match &mut self.stream {
                Wire::Relay(stream) => stream.write_until(data, self.deadline),
                Wire::Local(stream) => {
                    stream.set_write_timeout(Some(remaining))?;
                    stream.write(data)
                }
            };
            match result {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => return other.map_err(normalize_timeout),
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        self.remaining().map(|_| ())
    }
}

/// In the order in which they were added. Each includes the earlier ones.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Protocol {
    Basic,
    Routing,
    Screen,
    Timed,
    Social,
}

pub(super) struct Link {
    tls: Connection,
    pub(super) protocol: Protocol,
    socket: TimedSocket,
}

fn exact_peer(chain: Option<&[CertificateDer<'_>]>, expected: &CertificateDer<'_>) -> bool {
    matches!(chain, Some([leaf]) if leaf.as_ref() == expected.as_ref())
}

impl Link {
    pub(super) fn relay_route(&self) -> Option<crate::pairing::RelayRoute> {
        match &self.socket.stream {
            Wire::Local(_) => None,
            Wire::Relay(stream) => Some(stream.route()),
        }
    }

    pub(super) fn interrupter(&self) -> io::Result<Box<dyn FnOnce() + Send>> {
        self.socket.stream.interrupt()
    }

    /// Discard buffered relay writes when the session cannot drain.
    /// Consuming the link prevents any later frames from reaching this session.
    pub(super) fn interrupt_relay(self) {
        if let Wire::Relay(stream) = &self.socket.stream {
            let interrupt = stream.interrupt();
            interrupt();
        }
    }

    pub(super) fn open(
        stream: TcpStream,
        role: Role,
        identity: &Identity,
        expected: &CertificateDer<'_>,
        deadline: Instant,
    ) -> io::Result<Self> {
        // A persistent profile must never be offered to an arbitrary caller.
        if identity.raw {
            return Err(refused());
        }
        let tls = identity.connection(role, expected, PROTOCOL)?;
        let mut link = Self::handshake(stream, tls, PROTOCOL, deadline)?;
        if !exact_peer(link.tls.peer_certificates(), expected) {
            return Err(refused());
        }
        match role {
            Role::Server => link.write(&ACCEPTED, deadline)?,
            Role::Client => {
                let mut ready = [0];
                link.read(deadline, |r| r.read_exact(&mut ready))?;
                if ready != ACCEPTED {
                    return Err(refused());
                }
            }
        }
        link.socket.remaining()?;
        Ok(link)
    }

    fn handshake(
        stream: impl Into<Wire>,
        mut tls: Connection,
        protocol: &[u8],
        deadline: Instant,
    ) -> io::Result<Self> {
        let mut socket = TimedSocket::new(stream, deadline)?;
        tls.complete_io(&mut socket)?;
        socket.remaining()?;
        validate(&tls, protocol)?;
        Ok(Self {
            tls,
            socket,
            protocol: Protocol::Basic,
        })
    }

    pub(super) fn wait_readable(&mut self, until: Instant) -> io::Result<bool> {
        match self.tls.reader().into_first_chunk() {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        // Peek without consuming a partial TLS record or starting a frame.
        self.socket.deadline = until;
        match self.socket.read_or_peek(&mut [0], true) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub(super) fn read<T>(
        &mut self,
        deadline: Instant,
        read: impl FnOnce(&mut dyn Read) -> io::Result<T>,
    ) -> io::Result<T> {
        self.socket.deadline = deadline;
        self.socket.remaining()?;
        let value = match &mut self.tls {
            Connection::Client(tls) => read(&mut Stream::new(tls, &mut self.socket)),
            Connection::Server(tls) => read(&mut Stream::new(tls, &mut self.socket)),
        }?;
        self.socket.remaining()?;
        Ok(value)
    }

    pub(super) fn partial_record(&mut self, until: Instant) -> Option<Instant> {
        self.socket.records.deadline(until)
    }

    /// Drain buffered plaintext first. Limit the number of socket operations
    /// so even a stream of TLS control records must yield to other sessions.
    pub(super) fn poll_frame(
        &mut self,
        decoder: &mut damson_core::frame::Decoder,
        deadline: Instant,
    ) -> io::Result<Option<damson_core::frame::Frame>> {
        self.socket.deadline = deadline;
        let mut budget = 8;
        loop {
            self.socket.remaining()?;
            match decoder.read(&mut self.tls.reader()) {
                Ok(frame) => {
                    self.socket.remaining()?;
                    return Ok(Some(frame));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
            if budget == 0 {
                return Ok(None);
            }
            budget -= 1;
            let read = match &mut self.socket.stream {
                Wire::Local(tcp) => {
                    tcp.set_nonblocking(true)?;
                    let result = self.tls.read_tls(&mut ReadyTcp {
                        stream: tcp,
                        records: &mut self.socket.records,
                    });
                    tcp.set_nonblocking(false)?;
                    result
                }
                Wire::Relay(relay) => {
                    if !relay.readable(None)? {
                        return Ok(None);
                    }
                    self.tls.read_tls(&mut self.socket)
                }
            };
            match read {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
            self.tls.process_new_packets().map_err(|_| refused())?;
            self.flush_records()?;
        }
    }

    #[cfg(test)]
    pub(super) fn renew(&mut self) -> io::Result<()> {
        match &mut self.tls {
            rustls::Connection::Client(c) => c.refresh_traffic_keys(),
            rustls::Connection::Server(c) => c.refresh_traffic_keys(),
        }
        .map_err(|_| refused())?;
        self.flush_records()
    }

    #[cfg(test)]
    pub(super) fn split_record(
        &mut self,
        n: usize,
        deadline: Instant,
    ) -> io::Result<impl FnOnce(&mut Self) -> io::Result<()> + use<>> {
        self.socket.deadline = deadline;
        let mut bytes = Vec::new();
        damson_core::frame::Frame::Receipt { id: 8 }.write_to(&mut bytes)?;
        self.tls.writer().write_all(&bytes)?;
        let mut record = Vec::new();
        self.tls.write_tls(&mut record)?;
        assert!(n < record.len());
        self.socket.write_all(&record[..n])?;
        Ok(move |link: &mut Self| link.socket.write_all(&record[n..]))
    }

    fn flush_records(&mut self) -> io::Result<()> {
        while self.tls.wants_write() {
            if self.tls.write_tls(&mut self.socket)? == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
        }
        Ok(())
    }

    pub(super) fn write(&mut self, bytes: &[u8], deadline: Instant) -> io::Result<()> {
        self.socket.deadline = deadline;
        self.socket.remaining()?;
        // A maximum-length frame with its header exceeds rustls's default buffer.
        for chunk in bytes.chunks(16 * 1024) {
            self.tls.writer().write_all(chunk)?;
            self.flush_records()?;
        }
        self.socket.remaining()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // macOS may reject setsockopt after the other side closes with unread
    // input. Bytes that arrived before that reset are still readable.
    #[cfg(target_os = "macos")]
    #[test]
    fn read_queued_bytes_after_reset() -> io::Result<()> {
        use std::net::{Ipv4Addr, TcpListener};
        let timeout = Duration::from_secs(2);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut stream = TcpStream::connect_timeout(&listener.local_addr()?, timeout)?;
        let (mut peer, _) = listener.accept()?;
        peer.set_write_timeout(Some(timeout))?;
        peer.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        stream.set_read_timeout(Some(timeout))?;
        peer.write_all(&[1])?;
        assert_eq!(stream.peek(&mut [0])?, 1);
        stream.write_all(&[2])?;
        assert_eq!(peer.peek(&mut [0])?, 1);
        drop(peer);

        let mut socket = TimedSocket {
            stream: stream.into(),
            records: RecordProgress::default(),
            deadline: Instant::now() + timeout,
        };
        let mut received = [0];
        socket.read_exact(&mut received)?;
        assert_eq!(received, [1]);
        Ok(())
    }

    #[test]
    fn tracking_survives_fragmented_headers_and_combined_reads() {
        let bytes = [23, 3, 3, 0, 3, 1, 2, 3, 23, 3, 3, 0, 1, 4];
        for i in 0..=bytes.len() {
            for j in i..=bytes.len() {
                let mut progress = RecordProgress::default();
                for (part, end) in [
                    (&bytes[..i], i),
                    (&bytes[i..j], j),
                    (&bytes[j..], bytes.len()),
                ] {
                    progress.observe(part);
                    assert_eq!(progress.partial(), !matches!(end, 0 | 8 | 14));
                }
            }
        }
    }

    #[test]
    fn only_a_new_record_can_restart_the_clock() {
        let first = Instant::now() + Duration::from_secs(2);
        let later = first + Duration::from_secs(1);
        let mut records = RecordProgress::default();
        for part in [&[23, 3][..], &[3, 0, 3], &[1, 2]] {
            records.observe(part);
            assert_eq!(records.deadline(first), Some(first));
            assert_eq!(records.deadline(later), Some(first));
        }
        records.observe(&[3, 23, 3, 3, 0, 2, 1]);
        assert_eq!(records.deadline(later), Some(later));
        assert_eq!(records.deadline(first), Some(first));
        assert_eq!(records.deadline(later), Some(first));
        records.observe(&[2]);
        assert_eq!(records.deadline(later), None);
    }

    #[test]
    fn accept_only_the_single_expected_leaf() {
        let expected = CertificateDer::from(&[1, 2][..]);
        let other = CertificateDer::from(&[1, 3][..]);
        assert!(exact_peer(Some(std::slice::from_ref(&expected)), &expected));
        assert!(!exact_peer(None, &expected));
        assert!(!exact_peer(Some(&[]), &expected));
        assert!(!exact_peer(Some(std::slice::from_ref(&other)), &expected));
        assert!(!exact_peer(Some(&[expected.clone(), other]), &expected));
    }

    #[test]
    fn offer_only_the_required_algorithms() {
        let p = provider().unwrap();
        assert_eq!(p.kx_groups.len(), 1);
        assert_eq!(p.kx_groups[0].name(), NamedGroup::X25519MLKEM768);
        assert_eq!(p.cipher_suites.len(), 1);
        assert_eq!(
            p.cipher_suites[0].suite(),
            rustls::CipherSuite::TLS13_AES_256_GCM_SHA384
        );
        assert_eq!(
            p.signature_verification_algorithms.supported_schemes(),
            [SignatureScheme::ML_DSA_65]
        );
    }
}
