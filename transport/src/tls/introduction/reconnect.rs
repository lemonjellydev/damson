//! Carry a fresh, protected listener pin on the connected stream.
//! The saved identity authenticates the peer independently of the connection route.
use super::{InvitationKey, Link, RequesterTrust, connect_with, fingerprint, refused};
use crate::stream::Wire;
use crate::tls::{Identity, Role, TimedSocket};
use ::aws_lc_rs::aead::{AES_256_GCM_SIV, Aad, MAX_TAG_LEN, NONCE_LEN, Nonce, RandomizedNonceKey};
use rustls::pki_types::CertificateDer;
use std::io::{self, Read, Write};
use std::time::Instant;

pub(super) const RECONNECT: &[u8] = b"damson-reconnect/1";
const PIN_LEN: usize = 32;
const OFFER_LEN: usize = NONCE_LEN + PIN_LEN + MAX_TAG_LEN;

fn context(listener: &[u8], caller: &[u8], challenge: &[u8]) -> Vec<u8> {
    let mut aad = RECONNECT.to_vec();
    aad.extend_from_slice(&fingerprint(listener));
    aad.extend_from_slice(&fingerprint(caller));
    aad.extend_from_slice(challenge);
    aad
}

impl Link {
    pub(crate) fn reconnect(
        stream: impl Into<Wire>,
        role: Role,
        identity: &Identity,
        expected: &[u8],
        rendezvous: &[u8; 32],
        deadline: Instant,
    ) -> io::Result<Self> {
        if !identity.is_raw()
            || !(1..=crate::pairing::MAX_CERT).contains(&expected.len())
            || identity.public_key() == expected
        {
            return Err(refused());
        }
        // A quiet caller must not hold the listener for the full setup budget.
        // Keep the offer and the whole outer handshake on one short deadline.
        let outer = deadline.min(Instant::now() + crate::pairing::REQUEST_TIMEOUT);
        let mut socket = TimedSocket::new(stream, outer)?;
        // Local reconnect retains its original wire format. On a relay, bind
        // the protected offer to this call before starting profile authentication.
        let mut challenge = [0; 32];
        let challenge: &[u8] = match &socket.stream {
            Wire::Local(_) => &[],
            Wire::Relay(_) => {
                match role {
                    Role::Client => {
                        aws_lc_rs::rand::fill(&mut challenge).map_err(|_| refused())?;
                        socket.write_all(&challenge)?;
                    }
                    Role::Server => socket.read_exact(&mut challenge)?,
                }
                &challenge
            }
        };
        let cipher =
            RandomizedNonceKey::new(&AES_256_GCM_SIV, rendezvous).map_err(|_| refused())?;
        let mut offer = [0; OFFER_LEN];

        // The listener must verify the caller's signature with the saved
        // key before presenting its own profile in the inner handshake.
        let mut link = match role {
            Role::Server => {
                let key = InvitationKey::generate()?;
                let aad = context(identity.public_key(), expected, challenge);
                let mut pin = key.pin;
                let (nonce, tag) = cipher
                    .seal_in_place_separate_tag(Aad::from(aad), &mut pin)
                    .map_err(|_| refused())?;
                let (prefix, body) = offer.split_at_mut(NONCE_LEN);
                prefix.copy_from_slice(nonce.as_ref());
                body[..PIN_LEN].copy_from_slice(&pin);
                body[PIN_LEN..].copy_from_slice(tag.as_ref());
                socket.write_all(&offer)?;
                key.accept_with(
                    socket.stream,
                    outer,
                    RequesterTrust::SavedProfile(fingerprint(expected)),
                )?
            }
            Role::Client => {
                socket.read_exact(&mut offer)?;
                let aad = context(expected, identity.public_key(), challenge);
                let mut sealed = offer;
                let (prefix, body) = sealed.split_at_mut(NONCE_LEN);
                let nonce = Nonce::try_assume_unique_for_key(prefix).map_err(|_| refused())?;
                let pin = cipher
                    .open_in_place(nonce, Aad::from(aad), body)
                    .map_err(|_| refused())?;
                connect_with(
                    socket.stream,
                    pin.try_into().map_err(|_| refused())?,
                    identity,
                    outer,
                    RECONNECT,
                )?
            }
        };
        // Require both stored profile keys even after authenticating the
        // temporary listener. Keep the saved contact and comparison values.
        link.confirm(
            role,
            identity,
            &CertificateDer::from(expected),
            &offer,
            deadline,
        )?;
        Ok(link)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{profile, streams};
    use std::time::Duration;

    #[test]
    fn only_the_pinned_caller_can_reach_profile_confirmation() -> io::Result<()> {
        let saved = profile("South");
        let replacement = profile("South");
        for caller in [&saved, &replacement] {
            let key = InvitationKey::generate()?;
            let (left, right) = streams()?;
            let until = Instant::now() + Duration::from_secs(3);
            std::thread::scope(|scope| -> io::Result<()> {
                let join = scope.spawn(|| connect_with(right, key.pin, caller, until, RECONNECT));
                let outer = key.accept_with(
                    left,
                    until,
                    RequesterTrust::SavedProfile(fingerprint(saved.public_key())),
                );
                let client = join.join().unwrap();
                if caller.public_key() == saved.public_key() {
                    let presented = client?.requester()?;
                    assert!(fingerprint(presented.as_ref()) == key.pin);
                    assert!(outer?.requester()?.as_ref() == saved.public_key());
                } else {
                    assert_eq!(outer.err().unwrap().kind(), io::ErrorKind::InvalidData);
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    use crate::pairing::{REQUEST_TIMEOUT, RelayRoute};
    use crate::stream::RelayStream;
    use crate::{SavedPeer, Session};
    use damson_core::PeerId;
    use std::net::TcpStream;
    use std::sync::{Arc, Mutex};

    const ROUTE: RelayRoute = RelayRoute {
        number: 7,
        endpoint: [1; 32],
    };
    struct Watched(TcpStream, Arc<Mutex<Vec<Instant>>>);
    impl RelayStream for Watched {
        fn route(&self) -> RelayRoute {
            ROUTE
        }
        fn interrupt(&self) -> Box<dyn FnOnce() + Send> {
            unreachable!()
        }
        fn readable(&mut self, _: Option<Instant>) -> io::Result<bool> {
            unreachable!()
        }
        fn read_until(&mut self, buf: &mut [u8], until: Instant) -> io::Result<usize> {
            self.0.set_read_timeout(Some(Duration::from_secs(3)))?;
            self.1.lock().unwrap().push(until);
            self.0.read(buf)
        }
        fn write_until(&mut self, buf: &[u8], until: Instant) -> io::Result<usize> {
            self.0.set_write_timeout(Some(Duration::from_secs(3)))?;
            self.1.lock().unwrap().push(until);
            self.0.write(buf)
        }
    }

    #[test]
    fn a_valid_offer_with_a_wrong_tls_key_never_extends_the_deadline() -> io::Result<()> {
        let (north, south, stranger) = (profile("North"), profile("South"), profile("South"));
        let mut secret = [0; 32];
        aws_lc_rs::rand::fill(&mut secret).unwrap();
        let cipher = || RandomizedNonceKey::new(&AES_256_GCM_SIV, &secret).unwrap();
        let until = Instant::now() + Duration::from_secs(60);
        for role in [Role::Server, Role::Client] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let (honest, mut other) = streams()?;
            for stream in [&honest, &other] {
                stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                stream.set_write_timeout(Some(Duration::from_secs(3)))?;
            }
            let wire = Wire::Relay(Box::new(Watched(honest, seen.clone())));
            let caller = matches!(role, Role::Client);
            std::thread::scope(|scope| -> io::Result<()> {
                let job = scope.spawn(|| {
                    let (own, friend) = if caller {
                        (&south, &north)
                    } else {
                        (&north, &south)
                    };
                    Link::reconnect(wire, role, own, friend.public_key(), &secret, until)
                });
                let mut challenge = [7; 32];
                if caller {
                    // Simulate a listener presenting a certificate that differs from the offer.
                    other.read_exact(&mut challenge)?;
                    let aad = context(north.public_key(), south.public_key(), &challenge);
                    let mut pin = InvitationKey::generate()?.pin;
                    let (nonce, tag) = cipher()
                        .seal_in_place_separate_tag(Aad::from(aad), &mut pin)
                        .unwrap();
                    other.write_all(&[nonce.as_ref(), &pin[..], tag.as_ref()].concat())?;
                    let trust = RequesterTrust::SavedProfile(fingerprint(south.public_key()));
                    let key = InvitationKey::generate()?;
                    assert!(key.accept_with(other, until, trust).is_err());
                } else {
                    // A caller with another profile.
                    other.write_all(&challenge)?;
                    let mut offer = [0; OFFER_LEN];
                    other.read_exact(&mut offer)?;
                    let aad = context(north.public_key(), south.public_key(), &challenge);
                    let (nonce, body) = offer.split_at_mut(NONCE_LEN);
                    let nonce = Nonce::try_assume_unique_for_key(nonce).unwrap();
                    let pin = cipher().open_in_place(nonce, Aad::from(aad), body).unwrap();
                    let pin = (&*pin).try_into().unwrap();
                    // In TLS 1.3 this side is done before the other one refuses.
                    let _ = connect_with(other, pin, &stranger, until, RECONNECT);
                }
                assert!(job.join().unwrap().is_err());
                Ok(())
            })?;
            let seen = seen.lock().unwrap();
            assert!(seen.len() > 3, "the handshake was reached");
            assert!(seen.iter().all(|t| *t <= Instant::now() + REQUEST_TIMEOUT));
        }

        Ok(())
    }

    #[test]
    fn profile_confirmation_and_readiness_share_the_remaining_time() -> io::Result<()> {
        let north = profile("North");
        let south = profile("South");
        let mut secret = [0; 32];
        aws_lc_rs::rand::fill(&mut secret).unwrap();
        // Exercise the underlying link separately. Otherwise the readiness
        // marker alone might get the extra time while confirmation times out.
        for (seconds, ready) in [(2, true), (8, true), (60, true), (8, false)] {
            let (a, b) = streams()?;
            let traces = [(); 2].map(|_| Arc::new(Mutex::new(Vec::new())));
            let first = Watched(a, traces[0].clone());
            let second = Watched(b, traces[1].clone());
            let start = Instant::now();
            let limit = start + Duration::from_secs(seconds);
            let connect = |wire, role, own: &Identity, other: &Identity| {
                let public_key = other.public_key();
                if ready {
                    let saved = SavedPeer {
                        peer: PeerId(7),
                        public_key,
                        rendezvous: &secret,
                    };
                    Session::reconnect_relayed(wire, ROUTE, role, own, saved, limit).map(|_| ())
                } else {
                    Link::reconnect(
                        Wire::Relay(Box::new(wire)),
                        role,
                        own,
                        public_key,
                        &secret,
                        limit,
                    )
                    .map(|_| ())
                }
            };
            std::thread::scope(|s| -> io::Result<()> {
                let client = s.spawn(|| connect(first, Role::Client, &north, &south));
                let server = connect(second, Role::Server, &south, &north);
                client.join().unwrap()?;
                server
            })?;
            let finish = Instant::now();
            for log in traces {
                let mut times = log.lock().unwrap();
                times.dedup();
                let cap = |n| {
                    let d = Duration::from_secs(n);
                    limit.min(start + d)..=limit.min(finish + d)
                };
                assert!(cap(5).contains(&times[0]));
                if seconds > 5 {
                    assert_eq!(times.len(), 2);
                    assert!(cap(12).contains(&times[1]));
                } else {
                    assert_eq!(times.len(), 1);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn listener_sends_a_fresh_fixed_size_offer_before_authentication() -> io::Result<()> {
        let local = profile("North");
        let saved = profile("South");
        let mut secret = [0; 32];
        aws_lc_rs::rand::fill(&mut secret).unwrap();
        let mut previous = None;
        for _ in 0..2 {
            let (left, right) = streams()?;
            let until = Instant::now() + Duration::from_secs(3);
            right.set_read_timeout(Some(Duration::from_secs(2)))?;
            std::thread::scope(|scope| -> io::Result<()> {
                let join = scope.spawn(|| {
                    Link::reconnect(
                        left,
                        Role::Server,
                        &local,
                        saved.public_key(),
                        &secret,
                        until,
                    )
                });
                right.shutdown(std::net::Shutdown::Write)?;
                let mut offer = Vec::new();
                right.take(61).read_to_end(&mut offer)?;
                assert!(join.join().unwrap().is_err());
                assert_eq!(offer.len(), 60);
                for marker in [
                    fingerprint(local.public_key()),
                    fingerprint(saved.public_key()),
                    secret,
                ] {
                    assert!(!offer.windows(marker.len()).any(|part| part == marker));
                }
                assert!(previous.as_ref() != Some(&offer));
                previous = Some(offer);
                Ok(())
            })?;
        }
        Ok(())
    }
}
