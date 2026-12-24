//! A manual invitation needs explicit approval. A reconnect also needs the
//! original profile key and a fresh offer protected by the saved shared secret.
use super::{
    profile::Friend,
    vault::{self, hex},
};
use crate::link::{CodeProblem, Request, RequestId};
use aws_lc_rs::digest::{self, SHA256};
use damson_transport::{
    Identity,
    pairing::{self, Code, Contact, Waiting},
};
use std::{
    fs, io,
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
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
        let mut offer = Self::new(identity)?;
        let code = Zeroizing::new(offer.code()?.into_bytes());
        let path = route(root, f);
        vault::write(&path, &f.route, ROUTE_CONTEXT, code).map_err(|_| io::ErrorKind::Other)?;
        offer.path = Some(path);
        Ok(offer)
    }
    fn receive(&mut self) -> io::Result<pairing::RequestId> {
        if let Some(result) = self.invitation.poll_receive() {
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
        let id = self.receive()?;
        if !self
            .invitation
            .requester(id)
            .is_some_and(|(_, key)| key == expected)
        {
            self.invitation.decline(id, deadline())?;
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.invitation.approve(id, deadline())
    }
    pub fn requests(&self) -> Vec<Request> {
        self.requests.iter().map(|(r, _)| r.clone()).collect()
    }
    pub fn poll(&mut self, next: &mut u64) -> bool {
        let count = self.requests.len();
        let pending = self.invitation.pending();
        self.requests.retain(|(_, id)| pending.contains(id));
        if let Ok(id) = self.receive()
            && let Some((name, _)) = self.invitation.requester(id)
        {
            *next += 1;
            self.requests.push((
                Request {
                    id: RequestId(*next),
                    name: name.to_owned(),
                    at: now(),
                },
                id,
            ));
            return true;
        }
        self.requests.len() != count
    }
    pub fn answer(&mut self, id: RequestId, accept: bool) -> io::Result<Option<Contact>> {
        let i = self
            .requests
            .iter()
            .position(|(r, _)| r.id == id)
            .ok_or(io::ErrorKind::NotFound)?;
        let (_, id) = self.requests.remove(i);
        if accept {
            self.invitation.approve(id, deadline()).map(Some)
        } else {
            self.invitation.decline(id, deadline())?;
            Ok(None)
        }
    }
}

// Connecting must not stop this profile from accepting the other side's request.
pub(super) struct Dial {
    starting: Option<JoinHandle<io::Result<Waiting>>>,
    pending: Option<Box<Waiting>>,
}
impl Drop for Dial {
    fn drop(&mut self) {
        // No detached worker may keep a profile open or connect after going offline.
        if let Some(job) = self.starting.take() {
            let _ = job.join();
        }
    }
}

impl Dial {
    pub fn new(text: &str, identity: &Identity) -> io::Result<Self> {
        let code = Code::parse(text)?;
        let profile = identity.clone();
        let job = thread::Builder::new().spawn(move || code.send_request(&profile, deadline()))?;
        Ok(Self {
            starting: Some(job),
            pending: None,
        })
    }
    pub fn reconnect(root: &Path, identity: &Identity, f: &Friend) -> Option<Self> {
        let data = vault::read(&route(root, f), &f.route, ROUTE_CONTEXT, 256).ok()?;
        Self::new(std::str::from_utf8(&data).ok()?, identity).ok()
    }
    pub fn poll(&mut self) -> Option<Result<Contact, CodeProblem>> {
        if self.starting.as_ref().is_some_and(JoinHandle::is_finished) {
            let wait = self.starting.take()?.join().ok().and_then(Result::ok);
            let Some(wait) = wait else {
                return Some(Err(CodeProblem::NotValid));
            };
            self.pending = Some(Box::new(wait));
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
                        CodeProblem::NotValid
                    } else {
                        CodeProblem::Uncertain
                    }
                })
                .and_then(|result| result.ok_or(CodeProblem::Declined)),
        )
    }
}
