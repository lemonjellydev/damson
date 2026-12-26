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
    pub fn resume(&mut self, expected: &[u8]) -> io::Result<Contact> {
        let id = self.receive(|key| key == expected)?;
        self.invitation.approve(id, deadline())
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

    pub fn answer(
        &mut self,
        id: RequestId,
        accept: bool,
        friends: &[Friend],
        connected: impl Fn(ChatId) -> bool,
    ) -> Result<Contact, Answered> {
        let i = self
            .requests
            .iter()
            .position(|(r, _)| r.id == id)
            .ok_or(Answered::Gone)?;
        // The chat may have reconnected since the request was displayed.
        // Leave the request pending without signaling the inviter's identity.
        if accept
            && let RequestMatch::SameKey(chat) = self.requests[i].0.known
            && connected(chat)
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
        self.invitation
            .approve_pending(id, deadline())
            .map_err(|_| Answered::Uncertain)?
            .ok_or(Answered::Gone)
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
            stopping: false,
        })
    }

    pub fn cancel(&mut self) {
        if let Some(opening) = &mut self.starting {
            opening.cancel();
        }
        self.pending = None;
        self.stopping = true;
    }

    pub fn asked(&self) -> bool {
        self.pending.is_some()
    }
    pub fn reconnect(root: &Path, identity: &Identity, f: &Friend) -> Option<Self> {
        if !f.can_connect() {
            return None;
        }
        let data = vault::read(&route(root, f), &f.route, ROUTE_CONTEXT, 256).ok()?;
        Self::new(std::str::from_utf8(&data).ok()?, identity).ok()
    }
    pub fn poll(&mut self) -> Option<Result<Contact, CodeProblem>> {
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
        Some(
            self.pending
                .take()?
                .decision(deadline())
                .map_err(|e| {
                    if e.kind() == io::ErrorKind::ConnectionAborted {
                        CodeProblem::NotFound
                    } else {
                        CodeProblem::Uncertain
                    }
                })
                .and_then(|result| result.ok_or(CodeProblem::Declined)),
        )
    }
}
