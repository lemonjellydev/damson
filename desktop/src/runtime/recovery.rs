//! A pending contact can attempt a saved connection only after a click
//! on its current action. Each attempt is bounded, including listener time.

use super::routing::directory::Error;
use super::*;
use std::io;

const RETRY_WINDOW: Duration = Duration::from_secs(20);
/// Delay between checks for a route record that was restored while running.
const RECORD_CHECK: Duration = Duration::from_secs(60);

pub(super) struct Start {
    initial: profile::Friend,
    proof: network::SessionStart,
}

pub(super) struct Recovery {
    id: u64,
    state: Resume,
    until: Option<Instant>,
}

impl Recovery {
    fn number() -> Option<u64> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
            .ok()
    }

    fn new() -> Option<Self> {
        Some(Self {
            id: Self::number()?,
            state: Resume::Ready(Self::number()?),
            until: None,
        })
    }

    fn accepts(&self, action: u64) -> bool {
        match self.state {
            Resume::Ready(id)
            | Resume::Failed(id)
            | Resume::Unavailable(id)
            | Resume::ClockBehind(id) => id == action,
            Resume::Trying | Resume::Lost => false,
        }
    }

    fn reset(&mut self, state: fn(u64) -> Resume) {
        self.until = None;
        self.state = Self::number().map_or(Resume::Trying, state);
    }
}
impl Talk {
    pub(super) fn retry_now(&mut self) {
        self.retry = Instant::now();
        self.route_backoff = false;
    }

    pub(super) fn stop_reconnect(&mut self) {
        self.routed = None;
        self.route_backoff = false;
        self.requested = false;
        self.listener = None;
        self.dial = None;
        self.resuming = None;
        if let Some(record) = &mut self.recovery {
            record.reset(Resume::Ready);
        }
    }
}

impl Worker<'_> {
    pub(super) fn incomplete(&mut self, answered: Option<u64>) {
        let mut pending = Vec::new();
        for (i, (f, t)) in self
            .profile
            .friends()
            .iter()
            .zip(&mut self.talks)
            .enumerate()
        {
            if f.bond.is_some() || f.vacant() {
                t.recovery = None;
                continue;
            }
            // The first save always precedes the readiness exchange.
            // Wait for that exchange to fail before offering recovery.
            if t.recovery.is_none() && self.commits.reserved(ChatId(i as u64), &f.public) {
                continue;
            }
            if t.recovery.is_none() {
                t.recovery = Recovery::new();
            }
            if let Some(record) = &t.recovery {
                pending.push(Unfinished {
                    id: record.id,
                    name: f.display().to_owned(),
                    state: if self.commits.reserved(ChatId(i as u64), &f.public) {
                        Resume::Trying
                    } else {
                        record.state
                    },
                });
            }
        }
        self.out.emit(Tell::Unfinished(answered, pending));
    }

    pub(super) fn resume_pairing(&mut self, action: u64) {
        if let Some(i) = self
            .talks
            .iter()
            .position(|t| t.recovery.as_ref().is_some_and(|r| r.accepts(action)))
            && let Some(f) = self.profile.friends().get(i)
            && let Some(r) = &mut self.talks[i].recovery
        {
            if self.online
                && f.bond.is_none()
                && !self.commits.reserved(ChatId(i as u64), &f.public)
            {
                r.state = Resume::Trying;
                r.until = Some(Instant::now() + RETRY_WINDOW);
                self.talks[i].retry = Instant::now();
            } else {
                // A refused action must not become valid again after reconnect.
                r.reset(Resume::Ready);
            }
        }
        if self.registry.is_some()
            && self.routes.is_none()
            && self
                .talks
                .iter()
                .any(|t| t.recovery.as_ref().is_some_and(|r| r.until.is_some()))
        {
            self.refresh_relays(true);
        }
        self.incomplete(Some(action));
    }

    /// Forget a pending contact. An attempt that is still running has to end first,
    /// since it can turn the contact into a friend.
    pub(super) fn dismiss_pairing(&mut self, row: u64) {
        let Some(i) = self.talks.iter().position(|t| {
            t.recovery
                .as_ref()
                .is_some_and(|r| r.id == row && r.until.is_none() && r.state != Resume::Trying)
        }) else {
            return;
        };
        let id = ChatId(i as u64);
        let public = &self.profile.friend(id).public;
        if self.commits.reserved(id, public) {
            return;
        }
        let full = profile::contacts(self.profile.friends()) == profile::MAX_FRIENDS;
        match self.profile.dismiss(id) {
            Ok((old, durable)) => {
                self.talks[i] = Talk::new();
                // An older profile can return after a power loss. Keep what it needs.
                if durable {
                    self.retire_route(&old);
                }
                if full {
                    self.out.emit(Tell::ContactLimit(None));
                }
                self.refresh_requests();
            }
            Err(_) => {
                if let Some(record) = &mut self.talks[i].recovery {
                    record.reset(Resume::Unavailable);
                }
            }
        }
        self.incomplete(None);
    }

    // Offline and quit may retain a finished readiness exchange. Neither
    // starts a new connection. Revocation instead discards the result.
    pub(super) fn end_retries(&mut self) {
        for i in 0..self.talks.len() {
            let talk = &mut self.talks[i];
            if let Some(mut start) = talk.resuming.take()
                && let Some(Ok(Ok(session))) = start.proof.stop()
            {
                self.finish_retry(ChatId(i as u64), start.initial);
                drop(session);
            }
            let id = ChatId(i as u64);
            if let Some(mut job) = self.talks[i].routed.take()
                && let Some(Ok(session)) = job.poll(self.profile.friend(id))
            {
                let initial = job.original.clone();
                drop(job);
                self.finish_retry(id, initial);
                drop(session);
            }
            self.talks[i].stop_reconnect();
        }
    }

    fn retry_failed(&mut self, i: usize, why: fn(u64) -> Resume) {
        let t = &mut self.talks[i];
        t.routed = None;
        t.listener = None;
        t.dial = None;
        t.resuming = None;
        // Slow only the reads within repeated searches. Extending the gap
        // between attempts can leave both peers waiting on the same interval.
        t.route_backoff = self.routes.is_some() && t.recovery.is_none() && t.route == Route::Ready;
        t.retry = Instant::now() + Duration::from_secs(2);
        if let Some(record) = &mut t.recovery {
            record.reset(why);
            self.incomplete(None);
        } else if t.reconnecting {
            t.reconnecting = false;
            self.chats();
        }
    }

    fn set_route(&mut self, i: usize, route: Route) {
        if std::mem::replace(&mut self.talks[i].route, route) != route {
            self.chats();
        }
    }

    /// Pause connection attempts until the record is restored or replaced.
    /// Keep the outbox bound to the original pairing.
    fn needs_pairing(&mut self, i: usize, route: Route) {
        self.set_route(i, route);
        self.retry_failed(i, |_| Resume::Lost);
        self.talks[i].retry = Instant::now() + RECORD_CHECK;
    }

    fn routed_retry(&mut self, i: usize, now: Instant) {
        let id = ChatId(i as u64);
        let friend = self.profile.friend(id);
        let pending = friend.bond.is_none();
        let talk = &mut self.talks[i];
        if let Some(job) = talk.routed.as_mut() {
            let Some(result) = job.poll(friend) else {
                return;
            };
            let initial = job.original.clone();
            let requested = job.pending_retry(&result) && !pending;
            let interrupted = job.background_retry && !talk.route_backoff;
            talk.routed = None;
            // A failed save ends the job after its record was read. Keep that
            // report until a whole attempt runs without a storage error.
            let failed = matches!(result, Err("storage"));
            self.set_route(
                i,
                if failed {
                    Route::Unavailable
                } else {
                    Route::Ready
                },
            );
            let talk = &mut self.talks[i];
            match result {
                Ok(session) => {
                    if !self.install_retry(id, initial, session) {
                        self.retry_failed(i, Resume::Unavailable);
                    } else if pending {
                        self.incomplete(None);
                    }
                }
                Err("storage") => self.retry_failed(i, Resume::Unavailable),
                Err(_) if requested => {
                    talk.retry_now();
                    talk.reconnecting = true;
                    talk.requested = true;
                }
                Err(_) => {
                    self.retry_failed(i, Resume::Failed);
                    // A click or new message just before the deadline still
                    // gets one full search at the normal polling interval.
                    if interrupted {
                        self.talks[i].route_backoff = false;
                    }
                }
            }
        } else if now >= talk.retry
            && let Some(routes) = &mut self.routes
        {
            // `reconnecting` is also set after a lost connection. Only a user
            // request may take a priority slot in the directory schedule.
            let requested = std::mem::take(&mut talk.requested) || pending;
            let background_retry = !requested && talk.route_backoff;
            match network::Reconnect::begin(&self.profile, id, routes, requested, background_retry)
            {
                Ok(job) => {
                    talk.routed = Some(job);
                    if talk.route.needs_pairing() || talk.route == Route::ClockBehind {
                        self.set_route(i, Route::Ready);
                    }
                }
                Err(Error::Missing) => self.needs_pairing(i, Route::Missing),
                Err(Error::Damaged) => self.needs_pairing(i, Route::Damaged),
                Err(Error::Rollback) => {
                    // Only the local journal has been read. A remote reply
                    // cannot trigger this notice or replace the checkpoint.
                    self.set_route(i, Route::ClockBehind);
                    self.retry_failed(i, Resume::ClockBehind);
                    self.talks[i].retry = Instant::now() + RECORD_CHECK;
                }
                Err(Error::Storage) => {
                    self.set_route(i, Route::Unavailable);
                    self.retry_failed(i, Resume::Unavailable);
                }
                Err(_) => self.retry_failed(i, Resume::Failed),
            }
        }
    }

    pub(super) fn reconnect(&mut self, i: usize, now: Instant) {
        let id = ChatId(i as u64);
        let f = self.profile.friend(id);
        if !f.can_connect() || self.commits.reserved(id, &f.public) {
            return;
        }
        let t = &mut self.talks[i];
        let pending = f.bond.is_none();
        // The search expires independently of the bounded confirmation
        // and readiness jobs. Collect their results even after the search.
        if pending {
            let Some(limit) = t.recovery.as_ref().and_then(|r| r.until) else {
                return;
            };
            // A relay job has its own limits for registration, lookup and
            // authentication. Its session can already be waiting here.
            if self.routes.is_none()
                && now >= limit
                && t.resuming.is_none()
                && !t.dial.as_ref().is_some_and(Dial::uncertain)
            {
                self.retry_failed(i, Resume::Failed);
                return;
            }
        }
        if self.routes.is_some() {
            self.routed_retry(i, now);
            return;
        }
        if self.registry.is_some() {
            // Missing Internet routes must never start a loopback listener.
            return;
        }
        let end = deadline();
        if let Some(start) = &mut t.resuming {
            if let Some(result) = start.proof.poll() {
                let initial = t.resuming.take().unwrap().initial;
                match result {
                    Ok(Ok(session)) => {
                        let connected = self.install_retry(id, initial, session);
                        if !connected {
                            self.retry_failed(i, Resume::Unavailable);
                        } else if pending {
                            self.incomplete(None);
                        }
                    }
                    _ => self.retry_failed(i, Resume::Failed),
                }
            }
        } else if let Some(offer) = &mut t.listener {
            if !offer.live() {
                self.retry_failed(i, Resume::Failed);
                return;
            }
            match Offer::resume(&mut t.listener, f, end) {
                Ok(Some(proof)) => {
                    t.resuming = Some(Start {
                        initial: f.clone(),
                        proof,
                    })
                }
                Ok(None) => (),
                Err(_) => self.retry_failed(i, Resume::Failed),
            }
        } else if let Some(job) = &mut t.dial {
            if let Some(result) = job.poll() {
                t.dial = None;
                // A stale offer can outlive a closed listener after a crash.
                // Only retry a missing peer before approval began.
                if pending && matches!(result, Err(CodeProblem::NotFound)) {
                    t.retry = now + Duration::from_secs(1);
                    return;
                }
                let Ok(contact) = result else {
                    self.retry_failed(i, Resume::Failed);
                    return;
                };
                if contact.public_key() != f.public {
                    self.retry_failed(i, Resume::Failed);
                    return;
                }
                let peer = f.peer;
                match contact.interrupter().and_then(|stop| {
                    network::Proof::spawn(stop, move || contact.start_chat(peer, end))
                }) {
                    Ok(proof) => {
                        t.resuming = Some(Start {
                            initial: f.clone(),
                            proof,
                        })
                    }
                    Err(_) => self.retry_failed(i, Resume::Failed),
                }
            }
        } else if now >= t.retry {
            t.retry = now + Duration::from_secs(1);
            // The smaller key publishes the encrypted offer for this pair.
            if self.profile.identity.public_key() < f.public.as_slice() {
                match Offer::publish(self.root, &self.profile.identity, f) {
                    Ok(offer) => t.listener = Some(offer),
                    Err(e) => {
                        self.retry_failed(
                            i,
                            if e.kind() == io::ErrorKind::Other {
                                Resume::Unavailable
                            } else {
                                Resume::Failed
                            },
                        );
                        return;
                    }
                }
            } else {
                match Dial::reconnect(self.root, &self.profile.identity, f) {
                    Ok(dial) => t.dial = dial,
                    Err(_) => {
                        self.retry_failed(i, Resume::Unavailable);
                        return;
                    }
                }
            }
            if t.reconnecting && t.dial.is_none() {
                t.reconnecting = false;
                self.chats();
            }
        }
    }
}
