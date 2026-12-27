//! Route negotiation runs inside an authenticated friend session.
//! The existing session remains the fallback until both ends have completed
//! the saved-friend handshake on a replacement stream.

use super::{Identity, RelayStream, Role, SavedPeer, Session, pairing::RelayRoute, tls};
use std::io;
use std::time::{Duration, Instant};

pub struct Rendezvous<'a> {
    link: &'a mut tls::Link,
    until: Instant,
    turn: u8,
    route: RelayRoute,
    role: Role,
}

impl Rendezvous<'_> {
    pub fn operator(&self) -> u8 {
        self.route.number
    }

    pub fn role(&self) -> Role {
        self.role
    }

    /// The peer receives the challenge only through the candidate address.
    pub fn challenge(&self) -> io::Result<[u8; 32]> {
        let mut bytes = [0; 32];
        aws_lc_rs::rand::fill(&mut bytes).map_err(|_| io::ErrorKind::Other)?;
        Ok(bytes)
    }

    /// Only a digest of a received datagram crosses the authenticated
    /// channel. Binding it to the receiver role rules out a reflected proof.
    pub fn verify_path(&mut self, sent: [u8; 32], received: Option<[u8; 32]>) -> io::Result<bool> {
        use aws_lc_rs::constant_time::verify_slices_are_equal;
        let client = matches!(self.role, Role::Client);
        let received = received.filter(|value| value != &sent);
        let local = received
            .map(|value| receipt(client, value))
            .unwrap_or_default();
        let reply = self.exchange(local)?;
        let valid = verify_slices_are_equal(&receipt(!client, sent), &reply).is_ok();
        self.agree(received.is_some() && valid)
    }

    /// Each peer writes one bounded control record before reading the other.
    /// No message, file or delivery frame can be dispatched during negotiation.
    pub fn exchange<const N: usize>(&mut self, data: [u8; N]) -> io::Result<[u8; N]> {
        if N == 0 || N > 64 || self.turn >= 8 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let header = [b'D', b'P', 1, self.turn, N as u8];
        let mut packet = [0; 69];
        packet[..5].copy_from_slice(&header);
        packet[5..5 + N].copy_from_slice(&data);
        self.link.write(&packet[..5 + N], self.until)?;
        self.link
            .read(self.until, |r| r.read_exact(&mut packet[..5 + N]))?;
        if packet[..5] != header {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.turn += 1;
        let mut result = [0; N];
        result.copy_from_slice(&packet[5..5 + N]);
        Ok(result)
    }

    /// Reserve time to agree on the result over the authenticated relay.
    pub fn attempt_deadline(&self) -> Instant {
        self.until
            .checked_sub(Duration::from_secs(3))
            .unwrap_or_else(Instant::now)
    }

    pub fn agree(&mut self, ok: bool) -> io::Result<bool> {
        match self.exchange([u8::from(ok)])? {
            [0] => Ok(false),
            [1] => Ok(ok),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

fn receipt(client: bool, value: [u8; 32]) -> [u8; 32] {
    use aws_lc_rs::digest::{Context, SHA256};
    let mut hash = Context::new(&SHA256);
    hash.update(b"damson-path-receipt/1");
    hash.update(&[u8::from(client)]);
    hash.update(&value);
    let mut result = [0; 32];
    result.copy_from_slice(hash.finish().as_ref());
    result
}

impl Session {
    /// Both peers must negotiate this version before using it. The caller
    /// must check that the friendship is active before offering any route,
    /// retain cancellation throughout setup, and recheck before dispatch.
    pub fn reconnect_routed<S: RelayStream>(
        stream: S,
        route: RelayRoute,
        role: Role,
        identity: &Identity,
        saved: SavedPeer<'_>,
        deadline: Instant,
        prepare: impl FnOnce(&mut Rendezvous<'_>) -> io::Result<Option<S>>,
    ) -> io::Result<Self> {
        let original = Self::reconnect_relayed(stream, route, role, identity, saved, deadline)?;
        original.negotiate(role, identity, saved, deadline, prepare)
    }

    pub(super) fn negotiate<S: RelayStream>(
        self,
        role: Role,
        identity: &Identity,
        saved: SavedPeer<'_>,
        deadline: Instant,
        prepare: impl FnOnce(&mut Rendezvous<'_>) -> io::Result<Option<S>>,
    ) -> io::Result<Self> {
        if !self.uses_v2() {
            return Ok(self);
        }
        let Some(route) = self.link.as_ref().and_then(tls::Link::relay_route) else {
            return Ok(self);
        };
        let mut original = self;
        let mut control = Rendezvous {
            route,
            role,
            link: original.link.as_mut().ok_or(io::ErrorKind::NotConnected)?,
            until: deadline,
            turn: 0,
        };
        let next = prepare(&mut control)?;
        let limit = control.attempt_deadline();
        if !control.agree(next.is_some() && Instant::now() < limit)? {
            return Ok(original);
        }
        let replacement = next.and_then(|candidate| {
            let new_route = candidate.route();
            if new_route.number != route.number || new_route.endpoint == route.endpoint {
                return None;
            }
            Self::reconnect_relayed(candidate, new_route, role, identity, saved, limit).ok()
        });
        if control.agree(replacement.is_some())? {
            replacement.ok_or(io::ErrorKind::NotConnected.into())
        } else {
            Ok(original)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn path_receipts_bind_the_receiver_and_the_challenge() {
        let value = [0x37; 32];
        assert_ne!(receipt(true, value), receipt(false, value));
        assert_ne!(receipt(false, value), receipt(false, [1; 32]));
        assert_ne!(receipt(true, value), value);
    }
}
