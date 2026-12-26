//! A manual invitation needs explicit approval. A reconnect also needs the
//! original profile key and a fresh offer protected by the saved shared secret.
use super::{
    profile::{Friend, has_room_for},
    vault::{self, hex},
};
use crate::link::{Answered, Bond, ChatId, CodeProblem, Request, RequestId, RequestMatch};
use aws_lc_rs::digest::{self, SHA256};
use damson_transport::{
    Identity,
    pairing::{self, Code, Contact, Opening, Waiting},
};
use std::{
    fs, io,
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

const ROUTE_CONTEXT: &[u8] = b"damson/loopback/1";

pub(super) fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(3)
}
pub(super) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn route(root: &Path, f: &Friend) -> PathBuf {
    let id = digest::digest(&SHA256, &f.route[..]);
    root.join(format!("{}.offer", hex(id.as_ref())))
}

/// The profile worker owns admission and storage. This job owns only the
/// stream and must release its interrupt handle before handing it back.
pub(super) struct Proof<T> {
    stop: Option<Box<dyn FnOnce() + Send>>,
    worker: Option<std::thread::JoinHandle<T>>,
}
impl<T: Send + 'static> Proof<T> {
    pub fn spawn(
        stop: Box<dyn FnOnce() + Send>,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<Self> {
        let worker = std::thread::Builder::new().spawn(f)?;
        Ok(Self {
            worker: Some(worker),
            stop: Some(stop),
        })
    }
    pub fn finished(&self) -> bool {
        self.worker.as_ref().is_some_and(|job| job.is_finished())
    }
    pub fn poll(&mut self) -> Option<io::Result<T>> {
        if !self.finished() {
            return None;
        }
        self.join()
    }
    // Readiness can finish between the last poll and cancellation.
    // Preserve a completed result when shutting down a profile.
    pub fn stop(&mut self) -> Option<io::Result<T>> {
        if !self.finished()
            && let Some(stop) = self.stop.take()
        {
            stop();
        }
        self.join()
    }
    fn join(&mut self) -> Option<io::Result<T>> {
        let result = self
            .worker
            .take()?
            .join()
            .map_err(|_| io::Error::other("contact worker stopped"));
        if result.is_ok() {
            self.stop = None;
        }
        Some(result)
    }
}
impl<T> Drop for Proof<T> {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(super) type SessionStart = Proof<io::Result<damson_transport::Session>>;

pub(super) struct Approval {
    pub public: Vec<u8>,
    pub result: Proof<Result<Contact, Answered>>,
}

pub(super) struct Offer {
    socket: TcpListener,
    invitation: pairing::Invitation,
    requests: Vec<(Request, pairing::RequestId)>,
    path: Option<PathBuf>,
    accept_after: Instant,
}

impl Drop for Offer {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = fs::remove_file(path);
        }
    }
}

impl Offer {
    pub fn new(identity: &Identity) -> io::Result<Self> {
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        socket.set_nonblocking(true)?;
        let invitation = pairing::Invitation::create(identity, &socket)?;
        Ok(Self {
            socket,
            invitation,
            requests: Vec::new(),
            path: None,
            accept_after: Instant::now(),
        })
    }
    pub fn code(&mut self) -> io::Result<String> {
        self.invitation.code()
    }
    pub fn live(&mut self) -> bool {
        self.invitation.is_active()
    }
    pub fn publish(root: &Path, identity: &Identity, f: &Friend) -> io::Result<Self> {
        if !f.can_connect() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut offer = Self::new(identity)?;
        let code = Zeroizing::new(offer.code()?.into_bytes());
        let path = route(root, f);
        vault::write(&path, &f.route, ROUTE_CONTEXT, code).map_err(|_| io::ErrorKind::Other)?;
        offer.path = Some(path);
        Ok(offer)
    }
    fn receive(&mut self, allow: impl FnOnce(&[u8]) -> bool) -> io::Result<pairing::RequestId> {
        if let Some(result) = self.invitation.poll_receive_if(allow) {
            return result;
        }
        if self.accept_after > Instant::now() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let (socket, _) = self.socket.accept()?;
        self.accept_after = Instant::now() + Duration::from_millis(100);
        socket.set_nonblocking(false)?;
        self.invitation
            .begin_receive(socket, Instant::now() + Duration::from_secs(1))?;
        Err(io::ErrorKind::WouldBlock.into())
    }
    pub fn resume(
        slot: &mut Option<Self>,
        friend: &Friend,
        end: Instant,
    ) -> io::Result<Option<SessionStart>> {
        let offer = slot.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        // The socket may close or present another identity before any
        // approval. Keep the listener for the expected peer.
        let Ok(id) = offer.receive(|key| key == friend.public) else {
            return Ok(None);
        };
        let stop = match offer.invitation.interrupter(id) {
            Ok(stop) => stop,
            Err(e) => {
                offer.invitation.dismiss(id);
                return Err(e);
            }
        };
        let mut offer = slot.take().ok_or(io::ErrorKind::NotConnected)?;
        let peer = friend.peer;
        let public = friend.public.clone();
        Proof::spawn(stop, move || {
            let contact = offer.invitation.approve(id, end)?;
            if contact.public_key() != public {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            contact.start_chat(peer, end)
        })
        .map(Some)
    }
    pub fn requests(&self) -> Vec<Request> {
        self.requests.iter().map(|(r, _)| r.clone()).collect()
    }
    pub fn poll(&mut self, next: &mut u64, friends: &[Friend]) -> bool {
        let mut changed = false;
        if let Ok(id) = self.receive(|key| !blocked(friends, key))
            && let Some((name, key)) = self.invitation.requester(id)
        {
            if let Some((known, name)) = classify(name, key, friends) {
                *next += 1;
                self.requests.push((
                    Request {
                        id: RequestId(*next),
                        known,
                        name: name.to_owned(),
                        at: now(),
                    },
                    id,
                ));
                changed = true;
            } else {
                self.invitation.dismiss(id);
            }
        }
        // A replacement request supersedes the earlier one from the same identity.
        // Remove the stale entry before publishing the refreshed list to the UI.
        let pending = self.invitation.pending();
        let count = self.requests.len();
        self.requests.retain(|(_, id)| pending.contains(id));
        changed || self.requests.len() != count
    }
    // An old button press must never approve a request whose identity
    // warning has changed since the window was drawn.
    pub fn refresh(&mut self, next: &mut u64, friends: &[Friend]) -> bool {
        let mut changed = false;
        self.requests.retain_mut(|(request, id)| {
            let Some((name, key)) = self.invitation.requester(*id) else {
                changed = true;
                return false;
            };
            let Some((known, name)) = classify(name, key, friends) else {
                self.invitation.dismiss(*id);
                changed = true;
                return false;
            };
            if request.known != known || request.name != name {
                *next += 1;
                request.id = RequestId(*next);
                request.name = name.to_owned();
                request.known = known;
                changed = true;
            }
            true
        });
        changed
    }

    fn select(
        &mut self,
        id: RequestId,
        accept: bool,
        friends: &[Friend],
        connected: impl Fn(ChatId) -> bool,
    ) -> Result<pairing::RequestId, Answered> {
        let i = self
            .requests
            .iter()
            .position(|(r, _)| r.id == id)
            .ok_or(Answered::Gone)?;
        // A pending friend may still appear as a new request. Use the
        // authenticated key even before the saved bond becomes visible.
        if accept
            && let Some((_, key)) = self.invitation.requester(self.requests[i].1)
            && let Some(i) = friends.iter().position(|f| f.public == key)
            && connected(ChatId(i as u64))
        {
            return Err(Answered::AlreadyConnected);
        }
        let (_, id) = self.requests.remove(i);
        if !accept {
            let _ = self.invitation.decline(id, deadline());
            return Err(Answered::Declined);
        }
        // The last slot may have filled while this request was on screen.
        // Decline before disclosing the inviter's identity or consuming the code.
        if self
            .invitation
            .requester(id)
            .is_some_and(|(_, key)| !has_room_for(friends, key))
        {
            if !self.invitation.pending().contains(&id) {
                return Err(Answered::Gone);
            }
            let _ = self.invitation.decline(id, deadline());
            return Err(Answered::ContactLimit);
        }
        if !self.invitation.pending().contains(&id) {
            return Err(Answered::Gone);
        }
        Ok(id)
    }

    pub fn begin(
        slot: &mut Option<Self>,
        request: RequestId,
        accept: bool,
        friends: &[Friend],
        connected: impl Fn(ChatId) -> bool,
    ) -> Result<Approval, Answered> {
        let offer = slot.as_mut().ok_or(Answered::Gone)?;
        let id = offer.select(request, accept, friends, connected)?;
        let (_, public) = offer.invitation.requester(id).ok_or(Answered::Gone)?;
        let public = public.to_vec();
        if blocked(friends, &public) {
            offer.invitation.dismiss(id);
            return Err(Answered::Gone);
        }
        let Ok(stop) = offer.invitation.interrupter(id) else {
            // No answer was sent. End the request on both sides.
            offer.invitation.dismiss(id);
            return Err(Answered::Gone);
        };
        let mut offer = slot.take().ok_or(Answered::Gone)?;
        let end = deadline();
        let result = Proof::spawn(stop, move || {
            offer
                .invitation
                .approve_pending(id, end)
                .map_err(|_| Answered::Uncertain)?
                .ok_or(Answered::Gone)
        })
        .map_err(|_| Answered::Gone)?;
        Ok(Approval { public, result })
    }
}

pub(super) fn blocked(friends: &[Friend], key: &[u8]) -> bool {
    friends
        .iter()
        .any(|f| f.bond == Some(Bond::Blocked) && f.public == key)
}

fn classify<'a>(
    name: &'a str,
    key: &[u8],
    friends: &'a [Friend],
) -> Option<(RequestMatch, &'a str)> {
    if let Some((i, friend)) = friends.iter().enumerate().find(|(_, f)| f.public == key) {
        match friend.bond {
            Some(Bond::Blocked) => return None,
            Some(Bond::Removed) => return Some((RequestMatch::Returning, friend.display())),
            Some(Bond::Friend) => {
                return Some((RequestMatch::SameKey(ChatId(i as u64)), friend.display()));
            }
            None => {}
        }
    }
    let namesake = friends.iter().any(|f| {
        f.bond == Some(Bond::Friend)
            && (crate::link::same_name(&f.name, name) || crate::link::same_name(f.display(), name))
    });
    Some((
        if namesake {
            RequestMatch::SameName
        } else {
            RequestMatch::New
        },
        name,
    ))
}

// Connecting must not stop this profile from accepting the other side's request.
pub(super) struct Dial {
    starting: Option<Opening>,
    pending: Option<Box<Waiting>>,
    confirming: Option<Proof<Result<Contact, CodeProblem>>>,
    // The inviter's identity is unknown until confirmation. Record any
    // withdrawal of consent by stable profile slot until this dial ends.
    excluded: Vec<ChatId>,
    stopping: bool,
}

impl Dial {
    pub fn new(text: &str, identity: &Identity) -> Result<Self, CodeProblem> {
        let code = Code::parse(text).map_err(|_| CodeProblem::NotValid)?;
        let opening = code
            .begin_request(identity, deadline())
            .map_err(|_| CodeProblem::NotConnected)?;
        Ok(Self {
            starting: Some(opening),
            pending: None,
            confirming: None,
            excluded: Vec::new(),
            stopping: false,
        })
    }

    pub fn exclude(&mut self, id: ChatId) {
        if !self.excluded.contains(&id) {
            self.excluded.push(id);
        }
    }
    pub fn excluded(&self, friends: &[Friend], public: &[u8]) -> bool {
        self.excluded
            .iter()
            .any(|id| friends[id.0 as usize].public == public)
    }
    pub fn cancel(&mut self) {
        if let Some(opening) = &mut self.starting {
            opening.cancel();
        }
        self.pending = None;
        self.stopping = true;
    }

    pub fn asked(&self) -> bool {
        self.pending.is_some() || self.confirming.is_some()
    }
    pub fn deciding(&mut self) -> bool {
        self.uncertain() || self.pending.as_mut().is_some_and(|p| p.ready())
    }
    pub fn uncertain(&self) -> bool {
        self.confirming.is_some()
    }
    pub fn reconnect(root: &Path, identity: &Identity, f: &Friend) -> io::Result<Option<Self>> {
        if !f.can_connect() {
            return Ok(None);
        }
        let path = route(root, f);
        let data = match vault::read(&path, &f.route, ROUTE_CONTEXT, 256) {
            Ok(data) => data,
            Err(_)
                if path
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(_) => return Err(io::ErrorKind::InvalidData.into()),
        };
        let code = std::str::from_utf8(&data).map_err(|_| io::ErrorKind::InvalidData)?;
        match Self::new(code, identity) {
            Ok(dial) => Ok(Some(dial)),
            Err(CodeProblem::NotValid) => Err(io::ErrorKind::InvalidData.into()),
            Err(_) => Ok(None),
        }
    }
    pub fn poll(&mut self) -> Option<Result<Contact, CodeProblem>> {
        if let Some(operation) = &mut self.confirming {
            if self.stopping {
                self.confirming = None;
                return Some(Err(CodeProblem::Uncertain));
            }
            return Some(operation.poll()?.unwrap_or(Err(CodeProblem::Uncertain)));
        }
        if let Some(opening) = &mut self.starting {
            let wait = opening.poll()?;
            self.starting = None;
            if !self.stopping {
                let Ok(wait) = wait else {
                    return Some(Err(CodeProblem::NotFound));
                };
                self.pending = Some(Box::new(wait));
                // Report arrival and service cancellation before taking a decision.
                return None;
            }
        }
        if self.stopping {
            return Some(Err(CodeProblem::Stopped));
        }
        if !self.pending.as_mut()?.ready() {
            return None;
        }
        let wait = self.pending.take()?;
        let limit = deadline();
        let result = wait.interrupter().and_then(|stop| {
            Proof::spawn(stop, move || {
                wait.decision(limit)
                    .map_err(|e| {
                        if e.kind() == io::ErrorKind::ConnectionAborted {
                            CodeProblem::NotFound
                        } else {
                            CodeProblem::Uncertain
                        }
                    })
                    .and_then(|x| x.ok_or(CodeProblem::Declined))
            })
        });
        match result {
            Ok(op) => {
                self.confirming = Some(op);
                None
            }
            Err(_) => Some(Err(CodeProblem::Uncertain)),
        }
    }
}
