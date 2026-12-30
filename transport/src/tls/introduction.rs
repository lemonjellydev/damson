//! The requester proves control of its profile key to a pinned temporary
//! endpoint. After approval a second handshake authenticates both profiles
//! inside the original connection.

use super::{
    Identity, Link, Protocol, Role, SIGNATURE, client_connection, exact_peer, provider, refused,
    server_connection, validate,
};
use crate::stream::Wire;
use ::aws_lc_rs::{
    digest,
    signature::{ML_DSA_65_SIGNING, PqdsaKeyPair},
};
use rustls::client::AlwaysResolvesClientRawPublicKeys;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{
    CertificateDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime,
};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{AlwaysResolvesServerRawPublicKeys, WebPkiClientVerifier};
use rustls::sign::CertifiedKey;
use rustls::{
    ClientConfig, Connection, DigitallySignedStruct, Error, ServerConfig, SignatureScheme, Stream,
};
use rustls::{DistinguishedName, RootCertStore};
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::time::Instant;

mod reconnect;

enum RequesterTrust {
    Certificate,
    Profile,
    SavedProfile([u8; 32]),
}

const INTRODUCE: &[u8] = b"damson-invite/1";
const CONFIRM: &[u8] = b"damson-confirm/1";
// Version 2 adds routing and status. Version 3 adds screen sharing during calls.
// Version 4 adds timed audio. Version 5 adds profile details.
// Every version requires the same pinned credentials and channel binding.
const CONFIRM_V2: &[u8] = b"damson-confirm/2";
const CONFIRM_V3: &[u8] = b"damson-confirm/3";
const CONFIRM_V4: &[u8] = b"damson-confirm/4";
const CONFIRM_V5: &[u8] = b"damson-confirm/5";

fn fingerprint(spki: &[u8]) -> [u8; 32] {
    let mut result = [0; 32];
    result.copy_from_slice(digest::digest(&digest::SHA256, spki).as_ref());
    result
}

impl Identity {
    /// Load a profile from a protected ML-DSA-65 PKCS#8 document. Only the
    /// public key is sent to the other profile, using TLS raw public keys.
    pub fn from_pkcs8(document: &[u8], name: &str) -> io::Result<Self> {
        if !crate::pairing::valid_name(name) {
            return Err(refused());
        }
        PqdsaKeyPair::from_pkcs8(&ML_DSA_65_SIGNING, document).map_err(|_| refused())?;
        let der = PrivatePkcs8KeyDer::from(document);
        let signing = rustls::crypto::aws_lc_rs::sign::any_supported_type(&der.into())
            .map_err(|_| refused())?;
        signing.choose_scheme(&[SIGNATURE]).ok_or_else(refused)?;
        let certificate =
            CertificateDer::from(signing.public_key().ok_or_else(refused)?.as_ref().to_vec());
        let key = Arc::new(CertifiedKey::new(vec![certificate.clone()], signing));
        Ok(Self {
            key: Arc::new(AlwaysResolvesClientRawPublicKeys::new(key.clone())),
            server: Arc::new(AlwaysResolvesServerRawPublicKeys::new(key)),
            raw: true,
            name: name.to_owned(),
            certificate,
        })
    }

    pub fn public_key(&self) -> &[u8] {
        self.certificate.as_ref()
    }

    pub(super) fn raw_connection(
        &self,
        role: Role,
        expected: &CertificateDer<'_>,
        protocol: &[u8],
        provider: Arc<CryptoProvider>,
    ) -> io::Result<Connection> {
        if protocol != CONFIRM {
            return Err(refused());
        }
        let pin = Pin {
            expected: fingerprint(expected.as_ref()),
            algorithms: provider.signature_verification_algorithms,
        };
        match role {
            Role::Client => {
                let mut config = ClientConfig::builder_with_provider(provider)
                    .with_protocol_versions(&[&rustls::version::TLS13])
                    .map_err(|_| refused())?
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(pin))
                    .with_client_cert_resolver(self.key.clone());
                config.alpn_protocols.push(CONFIRM_V5.to_vec());
                config.alpn_protocols.push(CONFIRM_V4.to_vec());
                config.alpn_protocols.push(CONFIRM_V3.to_vec());
                config.alpn_protocols.push(CONFIRM_V2.to_vec());
                client_connection(config, protocol)
            }
            Role::Server => {
                let mut config = ServerConfig::builder_with_provider(provider)
                    .with_protocol_versions(&[&rustls::version::TLS13])
                    .map_err(|_| refused())?
                    .with_client_cert_verifier(Arc::new(RawRequester {
                        expected: Some(pin.expected),
                        algorithms: pin.algorithms,
                    }))
                    .with_cert_resolver(self.server.clone());
                config.alpn_protocols.push(CONFIRM_V5.to_vec());
                config.alpn_protocols.push(CONFIRM_V4.to_vec());
                config.alpn_protocols.push(CONFIRM_V3.to_vec());
                config.alpn_protocols.push(CONFIRM_V2.to_vec());
                server_connection(config, protocol)
            }
        }
    }
}

// An unpinned request proves possession but grants no access. Confirmation
// pins the already selected key and verifies its signature again.
#[derive(Debug)]
struct RawRequester {
    expected: Option<[u8; 32]>,
    algorithms: WebPkiSupportedAlgorithms,
}
impl ClientCertVerifier for RawRequester {
    fn requires_raw_public_keys(&self) -> bool {
        true
    }
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SIGNATURE]
    }
    fn verify_client_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        if !chain.is_empty()
            || !(1..=crate::pairing::MAX_CERT).contains(&cert.len())
            || self
                .expected
                .is_some_and(|pin| pin != fingerprint(cert.as_ref()))
        {
            return Err(Error::InvalidCertificate(
                rustls::CertificateError::BadEncoding,
            ));
        }
        Ok(ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.3 required".into()))
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        key: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(key.as_ref()),
            signature,
            &self.algorithms,
        )
    }
}

#[derive(Clone)]
pub(crate) struct InvitationKey {
    key: Arc<CertifiedKey>,
    pub(crate) pin: [u8; 32],
}

impl InvitationKey {
    pub(crate) fn generate() -> io::Result<Self> {
        let pair = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).map_err(|_| refused())?;
        let document = pair.to_pkcs8v1().map_err(|_| refused())?;
        let der = PrivatePkcs8KeyDer::from(document.as_ref());
        let signing = rustls::crypto::aws_lc_rs::sign::any_supported_type(&der.into())
            .map_err(|_| refused())?;
        let spki = signing.public_key().ok_or_else(refused)?.as_ref().to_vec();
        let pin = fingerprint(&spki);
        let key = CertifiedKey::new(vec![CertificateDer::from(spki)], signing);
        Ok(Self {
            key: Arc::new(key),
            pin,
        })
    }

    pub(crate) fn accept(
        &self,
        stream: impl Into<Wire>,
        deadline: Instant,
        raw: bool,
    ) -> io::Result<Link> {
        self.accept_with(
            stream,
            deadline,
            if raw {
                RequesterTrust::Profile
            } else {
                RequesterTrust::Certificate
            },
        )
    }

    fn accept_with(
        &self,
        stream: impl Into<Wire>,
        deadline: Instant,
        requester: RequesterTrust,
    ) -> io::Result<Link> {
        // A reconnect must check the saved key in the outer handshake.
        // Only a new invitation may admit a previously unknown requester.
        let crypto = provider()?;
        let raw = |expected| {
            Arc::new(RawRequester {
                expected,
                algorithms: crypto.signature_verification_algorithms,
            })
        };
        let (protocol, verifier): (_, Arc<dyn ClientCertVerifier>) = match requester {
            RequesterTrust::Certificate => (INTRODUCE, Arc::new(Requester(crypto.clone()))),
            RequesterTrust::Profile => (INTRODUCE, raw(None)),
            RequesterTrust::SavedProfile(pin) => (reconnect::RECONNECT, raw(Some(pin))),
        };
        let config = ServerConfig::builder_with_provider(crypto.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| refused())?
            .with_client_cert_verifier(verifier)
            .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(
                self.key.clone(),
            )));
        Link::handshake(
            stream,
            server_connection(config, protocol)?,
            protocol,
            deadline,
        )
    }
}

// A requester is a stranger. Verify its single self-signed profile for
// both TLS roles and check proof of possession in CertificateVerify.
// Trust is granted separately by approving this exact credential.
#[derive(Debug)]
struct Requester(Arc<CryptoProvider>);

impl ClientCertVerifier for Requester {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SIGNATURE]
    }
    fn verify_client_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        if !chain.is_empty() || cert.len() > crate::pairing::MAX_CERT {
            return Err(Error::InvalidCertificate(
                rustls::CertificateError::BadEncoding,
            ));
        }
        let mut roots = RootCertStore::empty();
        roots.add(cert.clone().into_owned())?;
        let roots = Arc::new(roots);
        let invalid = |_| Error::InvalidCertificate(rustls::CertificateError::BadEncoding);
        let name = ServerName::try_from(super::NAME).map_err(|_| Error::UnsupportedNameType)?;
        rustls::client::WebPkiServerVerifier::builder_with_provider(roots.clone(), self.0.clone())
            .build()
            .map_err(invalid)?
            .verify_server_cert(cert, chain, &name, &[], now)?;
        WebPkiClientVerifier::builder_with_provider(roots, self.0.clone())
            .build()
            .map_err(invalid)?
            .verify_client_cert(cert, chain, now)
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.3 required".into()))
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }
}

// RFC 7250. The pasted code pins one raw public key instead of a CA or DNS
// name. Rustls verifies proof of possession using the same ML-DSA policy
// as the profile handshake. Never accept a certificate chain on this path.
#[derive(Debug)]
struct Pin {
    expected: [u8; 32],
    algorithms: WebPkiSupportedAlgorithms,
}
impl ServerCertVerifier for Pin {
    fn requires_raw_public_keys(&self) -> bool {
        true
    }
    fn verify_server_cert(
        &self,
        key: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        ocsp: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if !chain.is_empty() || !ocsp.is_empty() || fingerprint(key.as_ref()) != self.expected {
            return Err(Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SIGNATURE]
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.3 required".into()))
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        key: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(key.as_ref()),
            signature,
            &self.algorithms,
        )
    }
}

pub(crate) fn connect(
    stream: impl Into<Wire>,
    pin: [u8; 32],
    profile: &Identity,
    deadline: Instant,
) -> io::Result<Link> {
    connect_with(stream, pin, profile, deadline, INTRODUCE)
}

fn connect_with(
    stream: impl Into<Wire>,
    pin: [u8; 32],
    profile: &Identity,
    deadline: Instant,
    protocol: &[u8],
) -> io::Result<Link> {
    let provider = provider()?;
    let verifier = Pin {
        expected: pin,
        algorithms: provider.signature_verification_algorithms,
    };
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| refused())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_cert_resolver(profile.key.clone());
    Link::handshake(
        stream,
        client_connection(config, protocol)?,
        protocol,
        deadline,
    )
}

// RFC 9266 binds the comparison value to this particular handshake.
fn binding(tls: &Connection) -> io::Result<[u8; 32]> {
    tls.export_keying_material([0; 32], b"EXPORTER-Channel-Binding", Some(&[]))
        .map_err(|_| refused())
}

impl Link {
    pub(crate) fn requester(&self) -> io::Result<CertificateDer<'static>> {
        let Some([cert]) = self.tls.peer_certificates() else {
            return Err(refused());
        };
        Ok(cert.clone().into_owned())
    }

    // An idle connection has neither buffered plaintext nor socket activity.
    pub(crate) fn waiting(&mut self) -> bool {
        if !matches!(self.tls.reader().into_first_chunk(), Err(e) if e.kind()==io::ErrorKind::WouldBlock)
        {
            return false;
        }
        self.socket.stream.idle()
    }

    pub(crate) fn request_id(&self) -> io::Result<[u8; 32]> {
        binding(&self.tls)
    }

    pub(crate) fn confirm(
        &mut self,
        role: Role,
        identity: &Identity,
        expected: &CertificateDer<'_>,
        invite: &[u8],
        deadline: Instant,
    ) -> io::Result<Comparison> {
        // Bind the profile exchange to the authenticated invitation channel.
        // Use the entire invitation as the TLS exporter context. The two
        // profile certificates are checked against the selected request.
        let channel = self
            .tls
            .export_keying_material([0; 32], b"EXPORTER-Damson-Invitation-v1", Some(invite))
            .map_err(|_| refused())?;
        let mut inner = identity.connection(role, expected, CONFIRM)?;
        self.socket.deadline = deadline;
        self.socket.remaining()?;
        inner.complete_io(self)?;
        let (version, protocol) = match inner.alpn_protocol() {
            Some(CONFIRM_V5) => (Protocol::Social, CONFIRM_V5),
            Some(CONFIRM_V4) => (Protocol::Timed, CONFIRM_V4),
            Some(CONFIRM_V3) => (Protocol::Screen, CONFIRM_V3),
            Some(CONFIRM_V2) => (Protocol::Routing, CONFIRM_V2),
            Some(CONFIRM) => (Protocol::Basic, CONFIRM),
            _ => return Err(refused()),
        };
        validate(&inner, protocol)?;
        if !exact_peer(inner.peer_certificates(), expected) {
            return Err(refused());
        }
        // Both endpoints must finish verifying the new peer before success.
        let mut reply = [0; 33];
        match &mut inner {
            Connection::Client(tls) => {
                let mut stream = Stream::new(tls, &mut *self);
                stream.write_all(&[1])?;
                stream.write_all(&channel)?;
                stream.flush()?;
                stream.read_exact(&mut reply)?;
                if reply[0] != 2 || reply[1..] != channel {
                    return Err(refused());
                }
            }
            Connection::Server(tls) => {
                let mut stream = Stream::new(tls, &mut *self);
                stream.read_exact(&mut reply)?;
                if reply[0] != 1 || reply[1..] != channel {
                    return Err(refused());
                }
                stream.write_all(&[2])?;
                stream.write_all(&channel)?;
                stream.flush()?;
            }
        }
        self.socket.remaining()?;
        let comparison = Comparison::new(&inner, role)?;
        self.protocol = version;
        Ok(comparison)
    }
}

// Distinct values prevent a person from verifying a contact by pasting
// their own displayed value. Both come from the full profile handshake.
pub(crate) struct Comparison {
    pub(crate) local: [u8; 32],
    pub(crate) remote: [u8; 32],
    pub(crate) rendezvous: [u8; 32],
}
impl Comparison {
    fn new(inner: &Connection, role: Role) -> io::Result<Self> {
        let export = |side: &[u8]| {
            inner
                .export_keying_material([0; 32], b"EXPORTER-Damson-Verify-v1", Some(side))
                .map_err(|_| refused())
        };
        let inviter = export(b"inviter")?;
        let requester = export(b"requester")?;
        let (local, remote) = match role {
            Role::Server => (inviter, requester),
            Role::Client => (requester, inviter),
        };
        let rendezvous = inner
            .export_keying_material([0; 32], b"EXPORTER-Damson-Local-Reconnect-v1", Some(&[]))
            .map_err(|_| refused())?;
        Ok(Self {
            local,
            remote,
            rendezvous,
        })
    }
}

// The inner handshake only sees the authenticated, encrypted outer stream.
// The absolute socket deadline applies across both layers.
impl Read for Link {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        Link::read(self, self.socket.deadline, |r| r.read(buf))
    }
}
impl Write for Link {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Link::write(self, buf, self.socket.deadline)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.socket.remaining().map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_invalid_requester_certificates_before_approval() {
        let verifier = Requester(provider().unwrap());
        let key = InvitationKey::generate().unwrap();
        let raw = &key.key.cert[0];
        let now = UnixTime::now();
        for bad in [
            vec![],
            vec![0; 64],
            vec![0; crate::pairing::MAX_CERT + 1],
            raw.to_vec(),
        ] {
            assert!(
                verifier
                    .verify_client_cert(&CertificateDer::from(bad), &[], now)
                    .is_err()
            );
        }
        assert!(
            verifier
                .verify_client_cert(raw, std::slice::from_ref(raw), now)
                .is_err()
        );
        assert!(verifier.client_auth_mandatory());
        assert_eq!(
            verifier.supported_verify_schemes(),
            [SignatureScheme::ML_DSA_65]
        );
    }

    #[test]
    fn require_the_pinned_raw_key_without_extra_certificates() {
        let key = InvitationKey::generate().unwrap();
        let other = InvitationKey::generate().unwrap();
        let raw = &key.key.cert[0];
        let verifier = Pin {
            expected: key.pin,
            algorithms: provider().unwrap().signature_verification_algorithms,
        };
        let name = ServerName::try_from(super::super::NAME).unwrap();
        let now = UnixTime::now();
        assert!(verifier.requires_raw_public_keys());
        assert_eq!(
            verifier.supported_verify_schemes(),
            [SignatureScheme::ML_DSA_65]
        );
        assert!(
            verifier
                .verify_server_cert(raw, &[], &name, &[], now)
                .is_ok()
        );
        assert!(
            verifier
                .verify_server_cert(&other.key.cert[0], &[], &name, &[], now)
                .is_err()
        );
        assert!(
            verifier
                .verify_server_cert(raw, std::slice::from_ref(raw), &name, &[], now)
                .is_err()
        );
    }
}
