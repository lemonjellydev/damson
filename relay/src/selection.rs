//! Choose two listeners before issuing an invitation. Dial only for the
//! reachability echo, leaving the authenticated request to the caller.
use super::{Connector, Listener, Tunnel, denied, expired};
use damson_transport::pairing::RelayCode;
use std::{
    io::{self, ErrorKind},
    time::Instant,
};

fn unavailable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::NotConnected | ErrorKind::TimedOut | ErrorKind::ConnectionReset
    )
}

// Two initial registrations run together. A single missing listener can
// then require each remaining candidate in turn. Reserve each a fair share
// without contacting additional operators while the current pair works.
fn registration_limit(end: Instant, attempts: usize) -> Instant {
    let now = Instant::now();
    now + end.saturating_duration_since(now) / attempts as u32
}

impl Connector {
    /// Candidates are in application preference order. Only contact another
    /// operator when a previous registration fails. Use a separate pool from
    /// saved contacts with space for all attempts, including pending closes.
    /// `WouldBlock` means that no operator was contacted because the pool
    /// lacks a slot for every candidate. More candidates than the pool's
    /// limit return `InvalidInput`.
    pub async fn listen_pair(&self, order: &[u8], end: Instant) -> io::Result<[Listener; 2]> {
        self.try_listen_pair(order, end)?.await
    }

    /// Reserve all candidates before starting either registration. An outer
    /// `WouldBlock` is local. Dropping the unpolled future releases every
    /// slot without contacting an operator.
    pub fn try_listen_pair<'a>(
        &'a self,
        order: &'a [u8],
        end: Instant,
    ) -> io::Result<impl Future<Output = io::Result<[Listener; 2]>> + 'a> {
        self.pool.check()?;
        if !(2..=4).contains(&order.len())
            || order
                .iter()
                .enumerate()
                .any(|(i, id)| !self.operators.contains_key(id) || order[..i].contains(id))
        {
            return Err(denied());
        }
        if Instant::now() >= end {
            return Err(expired());
        }
        // A failed candidate keeps its slot while closing, so a replacement
        // needs another. Without all of them, a shortage on this computer
        // could expose it to an operator for a pair it cannot complete.
        let slots = self.pool.reserve(order.len())?;
        Ok(Box::pin(self.register_pair(order, end, slots)))
    }

    async fn register_pair(
        &self,
        order: &[u8],
        end: Instant,
        mut slots: super::Reservation,
    ) -> io::Result<[Listener; 2]> {
        self.pool.check()?;
        if Instant::now() >= end {
            return Err(expired());
        }
        let first = registration_limit(end, order.len() - 1);
        let (a, b) = (slots.take()?, slots.take()?);
        let (a, b) = tokio::join!(
            self.listen_with(a, order[0], first),
            self.listen_with(b, order[1], first)
        );
        let mut ready = Vec::with_capacity(2);
        for attempt in [a, b] {
            match attempt {
                Ok(l) if l.reachable() => ready.push(l),
                Err(e) if !unavailable(&e) => return Err(e),
                _ => {}
            }
        }
        match (ready.len(), &order[2..]) {
            (2, _) => {}
            (1, rest) => {
                for (i, id) in rest.iter().enumerate() {
                    let until = registration_limit(end, rest.len() - i);
                    match self.listen_with(slots.take()?, *id, until).await {
                        Ok(l) if l.reachable() => {
                            ready.push(l);
                            break;
                        }
                        Err(e) if !unavailable(&e) => return Err(e),
                        _ => {}
                    }
                }
            }
            (0, [a, b]) => {
                let (x, y) = (slots.take()?, slots.take()?);
                match tokio::try_join!(self.listen_with(x, *a, end), self.listen_with(y, *b, end)) {
                    Ok((x, y)) => ready.extend([x, y]),
                    Err(e) if !unavailable(&e) => return Err(e),
                    _ => {}
                }
            }
            _ => {}
        }
        self.pool.check()?;
        if Instant::now() >= end {
            return Err(expired());
        }
        let [first, second]: [Listener; 2] =
            ready.try_into().map_err(|_| ErrorKind::NotConnected)?;
        if !first.reachable() || !second.reachable() {
            return Err(ErrorKind::NotConnected.into());
        }
        if !self.approves([first.route(), second.route()]) {
            return Err(denied());
        }
        Ok([first, second])
    }

    /// Probe the primary first. A failed echo can use the backup within the
    /// same deadline. Never call this again to retry a started friend request.
    /// `WouldBlock` means that the pool lacks the two slots and no operator
    /// was contacted.
    pub async fn probe_invitation(&self, code: &RelayCode, end: Instant) -> io::Result<Tunnel> {
        self.pool.check()?;
        let routes = code.routes();
        if !self.approves(routes) {
            return Err(denied());
        }
        if Instant::now() >= end {
            return Err(expired());
        }
        // The primary can still be closing when the backup starts.
        let mut slots = self.pool.reserve(routes.len())?;
        let result = match self.connect_with(slots.take()?, routes[0], end).await {
            Err(first) if unavailable(&first) => {
                match self.connect_with(slots.take()?, routes[1], end).await {
                    Err(e) if unavailable(&e) && first.kind() == ErrorKind::ConnectionReset => {
                        Err(first)
                    }
                    result => result,
                }
            }
            x => x,
        }?;
        self.pool.check()?;
        if Instant::now() >= end {
            return Err(expired());
        }
        Ok(result)
    }
}
