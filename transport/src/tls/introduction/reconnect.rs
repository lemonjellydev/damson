//! Carry a fresh, protected listener pin on the connected stream.
//! A route tells us where to try, never which profile to trust.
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
        let mut socket = TimedSocket::new(stream, deadline)?;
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
                    deadline,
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
                    deadline,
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
