//! A manual invitation needs explicit approval. A reconnect also needs the
//! original profile key and a fresh offer protected by the saved shared secret.
use super::{
    profile::Opened,
    routing::{
        self, Candidate, Credentials, Links, Offers, Res, Tunnel, directory, record, schedule,
    },
};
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
use damson_transport::{Session, pairing::RelayCode};
use std::{
    fs, io,
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::oneshot,
    task::{JoinHandle, JoinSet},
};
use zeroize::Zeroizing;

pub(super) struct Job<T> {
    rx: oneshot::Receiver<Res<T>>,
    job: JoinHandle<()>,
}
impl<T: Send + 'static> Job<T> {
    pub(super) fn spawn(f: impl Future<Output = Res<T>> + Send + 'static) -> Self {
        let (tx, rx) = oneshot::channel();
        let job = tokio::spawn(async move {
            let _ = tx.send(f.await);
        });
        Self { rx, job }
    }
    pub fn poll(&mut self) -> Option<Res<T>> {
        match self.rx.try_recv() {
            Ok(v) => Some(v),
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => Some(Err("canceled")),
        }
    }
}
impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.job.abort();
    }
}

const ROUTE_CONTEXT: &[u8] = b"damson/loopback/1";

pub(super) fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(3)
}
/// Limit for one background step of an introduction. A round trip through a
/// relay crosses four network paths, and a step can need several round trips.
/// Matches the transport's own request timeout.
pub(super) fn introduction_deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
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

enum Intake {
    Local(TcpListener),
    Routed(Box<RelayIntake>),
}
struct RelayIntake {
    incoming: tokio::sync::mpsc::Receiver<Tunnel>,
    _listeners: JoinSet<()>,
    status: [damson_relay::ListenerStatus; 2],
}
pub(super) struct Offer {
    intake: Intake,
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
    pub fn prepare(links: &Links) -> Job<Offers> {
        Job::spawn(Offers::create(links.introductions.clone()))
    }
    pub fn routed(identity: &Identity, ready: Offers) -> io::Result<Self> {
        let invitation = pairing::Invitation::create_relayed(identity, ready.routes)?;
        let status = ready.status();
        let (incoming, jobs) = ready.listen();
        Ok(Self {
            intake: Intake::Routed(Box::new(RelayIntake {
                incoming,
                _listeners: jobs,
                status,
            })),
            invitation,
            requests: Vec::new(),
            path: None,
            accept_after: Instant::now(),
        })
    }
    pub fn new(identity: &Identity) -> io::Result<Self> {
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        socket.set_nonblocking(true)?;
        let invitation = pairing::Invitation::create(identity, &socket)?;
        Ok(Self {
            intake: Intake::Local(socket),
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
            && match &self.intake {
                Intake::Local(_) => true,
                Intake::Routed(r) => {
                    !r.incoming.is_closed() && r.status.iter().any(|s| s.is_active())
                }
            }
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
        let socket = match &mut self.intake {
            Intake::Local(socket) => socket.accept()?.0,
            Intake::Routed(r) => {
                if let Ok(tunnel) = r.incoming.try_recv() {
                    self.invitation
                        .begin_relay_receive(tunnel, introduction_deadline())?;
                }
                return Err(io::ErrorKind::WouldBlock.into());
            }
        };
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
        self.requests
            .retain(|(_, id)| pending.contains(id) || self.invitation.replacing(*id));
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
        if self.invitation.replacing(id) {
            return Err(Answered::Gone);
        }
        if !accept {
            let _ = self.invitation.begin_decline(id, deadline());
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
            let _ = self.invitation.begin_decline(id, deadline());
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
        let end = introduction_deadline();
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
type Probe = (Job<(Tunnel, RelayCode)>, Identity);
pub(super) struct Dial {
    probing: Option<Probe>,
    starting: Option<Opening>,
    pending: Option<Box<Waiting>>,
    confirming: Option<Proof<Result<Contact, CodeProblem>>>,
    // The inviter's identity is unknown until confirmation. Record any
    // withdrawal of consent by stable profile slot until this dial ends.
    excluded: Vec<ChatId>,
    stopping: bool,
}

pub(super) enum RouteError {
    Invalid,
    UnknownOperator,
}
impl Dial {
    pub fn routed(text: &str, identity: &Identity, links: &Links) -> Result<Self, RouteError> {
        let connector = links.introductions.clone();
        let mut why = RouteError::Invalid;
        let code = RelayCode::parse(text, |routes| {
            if routes
                .iter()
                .any(|r| !connector.operator_numbers().any(|id| id == r.number))
            {
                why = RouteError::UnknownOperator;
                return false;
            }
            connector.approves(routes)
        })
        .map_err(|_| why)?;
        let job = Job::spawn(routing::probe(connector, code));
        Ok(Self {
            probing: Some((job, identity.clone())),
            starting: None,
            pending: None,
            confirming: None,
            excluded: Vec::new(),
            stopping: false,
        })
    }
    pub fn new(text: &str, identity: &Identity) -> Result<Self, CodeProblem> {
        let code = Code::parse(text).map_err(|_| CodeProblem::NotValid)?;
        let opening = code
            .begin_request(identity, deadline())
            .map_err(|_| CodeProblem::NotConnected)?;
        Ok(Self {
            probing: None,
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
        self.probing = None;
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
        if let Some((probe, _)) = &mut self.probing {
            let stream = probe.poll()?;
            let (_, id) = self.probing.take()?;
            let Ok((t, code)) = stream else {
                return Some(Err(CodeProblem::NotFound));
            };
            match code.begin_request(&id, t, introduction_deadline()) {
                Ok(opening) => self.starting = Some(opening),
                Err(_) => return Some(Err(CodeProblem::NotConnected)),
            }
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
        let limit = introduction_deadline();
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

pub struct Reconnect {
    pub(super) original: Friend,
    lease: record::Lease,
    job: Job<Session>,
    retry: schedule::Retry,
    listens: bool,
    pub(super) background_retry: bool,
}
impl Drop for Reconnect {
    fn drop(&mut self) {
        self.lease.retire();
    }
}
impl Reconnect {
    pub fn message(&self) {
        self.retry.message();
    }

    pub fn request(&mut self) {
        self.retry.request();
    }
    /// Whether the next job inherits a user request. A listener enters the
    /// directory schedule only after relay registration. If registration
    /// failed, its request was still served and must not repeat by itself.
    pub fn pending_retry(&self, result: &Res<Session>) -> bool {
        // After publication the ticket has already been consumed. A new
        // click at the listening deadline belongs to the next registration.
        // A directory rollover before registration did not serve the click.
        if self.listens && !matches!(result, Err("listen-limit" | "rollover")) {
            self.retry.repeated()
        } else {
            self.retry.pending()
        }
    }
    pub fn begin(
        p: &Opened,
        id: ChatId,
        routes: &mut routing::Routes,
        requested: bool,
        background_retry: bool,
    ) -> Result<Self, directory::Error> {
        let f = p.friend(id);
        let server = p.identity.public_key() < f.public.as_slice();
        let now = now() as u64;
        let lease = record::Lease::default();
        let (mut retry, ticket) = schedule::ticket();
        if requested {
            retry.request();
        }
        let mut service = record::Service::new(p, f, lease.clone(), server, now, routes, ticket)?;
        let owner = Credentials {
            proofs: routes.pool.proofs.clone(),
            direct: routes.direct.clone(),
            lease: lease.clone(),
            identity: p.identity.clone(),
            friend: f.clone(),
        };
        let connector = routes.links.saved.clone();
        let listeners = routes.listeners.clone();
        let budget = retry.budget();
        let job = Job::spawn(async move {
            let (session, _) = if server {
                let offers = Offers::for_reconnect(&connector, &listeners, &budget, || {
                    service.check_period()
                })
                .await?;
                // A publication can reach the directory before its acknowledgment
                // times out. Keep the approved endpoints available for the usual
                // listening window. Only successful peer authentication opens a chat.
                let posted = match service.post(offers.routes).await {
                    Ok(validity) => Some(validity),
                    Err(directory::Error::Timeout) => None,
                    Err(error) => return Err(directory_problem(error)),
                };
                let extend = posted
                    .filter(|_| background_retry)
                    .map(|validity| routing::Renewal {
                        connector: &connector,
                        listeners: &listeners,
                        budget: &budget,
                        validity,
                    });
                offers.saved(&owner, extend).await?
            } else {
                let stream = budget
                    .run(find_route(
                        &mut service,
                        connector,
                        &budget,
                        &listeners,
                        background_retry,
                    ))
                    .await
                    .ok_or("timeout")??;
                routing::resume(&owner, stream).await?
            };
            Ok(session)
        });
        Ok(Self {
            original: f.clone(),
            retry,
            lease,
            job,
            listens: server,
            background_retry,
        })
    }
    pub fn poll(&mut self, f: &Friend) -> Option<Res<Session>> {
        if !f.can_connect()
            || self.original.bond != f.bond
            || self.original.peer != f.peer
            || self.original.route != f.route
            || self.original.public != f.public
        {
            return Some(Err("retired"));
        }
        self.job.poll()
    }
}

fn directory_problem(error: directory::Error) -> &'static str {
    if error == directory::Error::Storage {
        "storage"
    } else {
        "lookup"
    }
}

#[derive(Default)]
struct ProbeBudget {
    sequence: Option<i64>,
    attempts: u8,
    launches: u8,
}

impl ProbeBudget {
    fn can_retry(&self) -> bool {
        self.attempts < 2 && self.launches < 3
    }

    fn start<T>(
        &mut self,
        sequence: i64,
        reserve: impl FnOnce() -> Res<Option<T>>,
    ) -> Res<Option<T>> {
        if self.sequence != Some(sequence) {
            self.sequence = Some(sequence);
            self.attempts = 0;
        }
        if !self.can_retry() {
            return Err("route limit");
        }
        // A local refusal still advances the sequence used to reject
        // older records. Only a reserved dial consumes an attempt.
        let dial = reserve()?;
        if dial.is_some() {
            self.attempts += 1;
            self.launches += 1;
        }
        Ok(dial)
    }
}

// Leave eight seconds of the listener window for directory latency and the echo.
const IDLE_READ_INTERVAL: Duration = Duration::from_secs(14);
const _: () = assert!(IDLE_READ_INTERVAL.as_secs() + 8 <= routing::LISTEN_WINDOW.as_secs());

// A known record may outlive its listener. Allow for the backup dial
// after 1.5 seconds and its 6.7-second setup before checking again.
const KNOWN_READ_INTERVAL: Duration = Duration::from_secs(10);

fn next_read(
    requested: tokio::time::Instant,
    retry: tokio::time::Instant,
    interval: Duration,
) -> tokio::time::Instant {
    // Queue and lookup time count toward the interval between requests.
    retry.max(requested + interval)
}

fn read_interval(
    background_retry: bool,
    answer: Result<i64, directory::Error>,
    prior: Option<i64>,
    awaiting_route: bool,
    dialing: bool,
    can_retry: bool,
) -> Duration {
    use directory::Error;
    if !background_retry {
        return Duration::ZERO;
    }
    match answer {
        Ok(seq) if (dialing || !can_retry) && prior == Some(seq) => KNOWN_READ_INTERVAL,
        Err(Error::NotFound | Error::Expired) if awaiting_route => IDLE_READ_INTERVAL,
        // A refused dial needs another read. An inconclusive reply also
        // needs early confirmation if an echo arrives during the pause.
        _ => Duration::ZERO,
    }
}

enum ReadWake<T> {
    Echo(T),
    Requested,
    Elapsed,
}

async fn wait_for_read<T>(
    probe: &mut Option<impl Future<Output = Res<T>> + Unpin>,
    completed: &mut Option<Res<T>>,
    current: bool,
    budget: &schedule::Budget,
    background_retry: bool,
    deadline: tokio::time::Instant,
) -> ReadWake<T> {
    let pause = async {
        if background_retry {
            tokio::select! {
                biased;
                _ = budget.requested() => ReadWake::Requested,
                _ = tokio::time::sleep_until(deadline) => ReadWake::Elapsed,
            }
        } else {
            tokio::time::sleep_until(deadline).await;
            ReadWake::Elapsed
        }
    };
    let Some(op) = probe.as_mut() else {
        return pause.await;
    };
    tokio::pin!(pause);
    tokio::select! {
        biased;
        result = op => {
            *probe = None;
            if current {
                if let Ok(stream) = result {
                    return ReadWake::Echo(stream);
                }
            } else {
                *completed = Some(result);
            }
            pause.await
        }
        wake = &mut pause => wake,
    }
}

// After first admission or manual retry, all reads and echoes share 26 seconds.
// A fresh signed record can supersede an echo in progress, never a proof.
async fn find_route(
    service: &mut record::Service,
    connector: std::sync::Arc<damson_relay::Connector>,
    budget: &schedule::Budget,
    listeners: &schedule::ListenerQueue,
    mut background_retry: bool,
) -> Res<Candidate> {
    use directory::Error;
    let mut probes = ProbeBudget::default();
    let mut awaiting_route = true;
    let mut waited = false;
    // Keep the initial polling cadence for explicit requests and unfinished pairings.
    let mut wait = if background_retry { 4000 } else { 180 };
    let mut probe = None;
    let mut completed: Option<Res<Candidate>> = None;
    let mut current = false;
    for _ in 0..18 {
        // Only a successful echo can survive an inconclusive directory read.
        // A fresh read can authorize a retry after any earlier failure.
        if matches!(completed, Some(Err(_))) {
            completed = None;
        }
        let read_at = tokio::time::Instant::now();
        let response = {
            let started = std::sync::atomic::AtomicBool::new(false);
            let query = service.find(&started);
            tokio::pin!(query);
            if let Some(op) = probe.as_mut() {
                tokio::select! {
                    biased;
                    answer = &mut query => answer,
                    result = op => {
                        let result: Res<Candidate> = result;
                        // Waiting for a slot cannot produce a conflicting answer.
                        // Once a read starts, finish it before accepting the echo.
                        let sent = started.load(std::sync::atomic::Ordering::Relaxed);
                        if current
                            && !sent
                            && matches!(&result, Ok(candidate) if candidate.usable())
                        {
                            return result;
                        }
                        // A read still in the queue will start after this failure.
                        // Its reply can authorize the one remaining probe attempt.
                        if sent || result.is_ok() {
                            completed = Some(result);
                        }
                        probe = None;
                        query.await
                    }
                }
            } else {
                query.await
            }
        };
        current = false;
        let mut pause_from = None;
        match response {
            Ok((seq, routes, age, validity)) => {
                if probes.sequence.is_some_and(|prior| seq < prior) {
                    return Err("lookup");
                }
                // A failed echo or one held through a long lookup gets one
                // retry only after a complete answer confirms the same pair.
                if matches!(&completed, Some(Ok(t)) if !t.usable()) {
                    completed = None;
                }
                let changed = probes.sequence != Some(seq);
                if changed || (probe.is_none() && completed.is_none() && probes.can_retry()) {
                    if awaiting_route
                        && (age >= routing::LISTEN_WINDOW.as_secs() || service.prior == Some(seq))
                    {
                        awaiting_route = false;
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        continue;
                    }
                    awaiting_route = false;
                    // Retire a superseded echo even if the pool is full.
                    completed = None;
                    drop(probe.take());
                    // Count a capacity wait toward the pause after a refusal.
                    // A reserved dial gets its full echo interval.
                    let start = tokio::time::Instant::now();
                    let turn = listeners
                        .dial_turn(budget, &mut waited, || {
                            connector.available_slots() > 0 || validity.check().is_err()
                        })
                        .await;
                    let next =
                        probes.start(seq, || routing::probe_saved(&connector, routes, validity))?;
                    drop(turn);
                    if next.is_none() {
                        pause_from = Some(start);
                    }
                    probe = next.map(Box::pin);
                    // Repeated refusals on the same record keep the backoff.
                    if changed || probe.is_some() {
                        wait = 650;
                    }
                }
                current = true;
            }
            Err(Error::Expired) => {
                probe = None;
                completed = None;
            }
            // No current route was confirmed. Keep polling an echo already
            // in flight, but require a complete matching result before proof.
            Err(
                Error::NotFound
                | Error::Rollback
                | Error::Timeout
                | Error::Unavailable
                | Error::NoNetwork
                | Error::FromFuture,
            ) => {}
            Err(other) => return Err(directory_problem(other)),
        }
        if current && let Some(result) = completed.take() {
            if let Ok(stream) = result {
                return Ok(stream);
            }
            wait = 180;
        }
        let retry =
            pause_from.unwrap_or_else(tokio::time::Instant::now) + Duration::from_millis(wait);
        let interval = read_interval(
            background_retry,
            response.map(|(seq, ..)| seq),
            service.prior,
            awaiting_route,
            probe.is_some(),
            probes.can_retry(),
        );
        match wait_for_read(
            &mut probe,
            &mut completed,
            current,
            budget,
            background_retry,
            next_read(read_at, retry, interval),
        )
        .await
        {
            ReadWake::Echo(stream) => return Ok(stream),
            ReadWake::Requested => {
                // Keep the active echo while checking for a newer record.
                background_retry = false;
                wait = if probe.is_some() { 650 } else { 180 };
                continue;
            }
            ReadWake::Elapsed => {}
        }
        // A successful echo can expire while awaiting a matching record.
        let idle = background_retry && probe.is_none() && completed.is_none();
        wait = (wait * 2).min(if idle { 8000 } else { 2000 });
    }
    Err("no contact")
}

#[cfg(test)]
mod tests {
    use super::{
        Duration, ProbeBudget, ReadWake, next_read, read_interval, schedule, wait_for_read,
    };

    #[test]
    fn background_reads_distinguish_known_missing_and_unconfirmed_routes() {
        use super::directory::Error;
        let known = |seq, dialing, can_retry| {
            read_interval(true, Ok(seq), Some(5), false, dialing, can_retry)
        };
        assert_eq!(known(5, true, true), Duration::from_secs(10));
        assert_eq!(known(5, false, false), Duration::from_secs(10));
        assert_eq!(known(5, false, true), Duration::ZERO);
        assert_eq!(known(6, true, true), Duration::ZERO);
        assert_eq!(known(6, false, false), Duration::ZERO);
        assert_eq!(
            read_interval(true, Ok(6), None, false, true, true),
            Duration::ZERO
        );
        assert_eq!(
            read_interval(false, Ok(5), Some(5), false, true, true),
            Duration::ZERO
        );
        assert_eq!(
            read_interval(false, Err(Error::NotFound), None, true, false, true),
            Duration::ZERO
        );
        for error in [Error::NotFound, Error::Expired] {
            assert_eq!(
                read_interval(true, Err(error), None, true, false, true),
                Duration::from_secs(14)
            );
            assert_eq!(
                read_interval(true, Err(error), Some(5), false, true, true),
                Duration::ZERO
            );
        }
        assert_eq!(
            read_interval(true, Err(Error::Timeout), None, true, false, true),
            Duration::ZERO
        );
    }

    #[test]
    fn an_active_or_failed_echo_allows_a_background_wakeup() {
        use std::task::{Context, Poll, Waker};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut cx = Context::from_waker(Waker::noop());
            let end = tokio::time::Instant::now() + Duration::from_secs(14);
            for click in [false, true] {
                for failed in [false, true] {
                    let (mut retry, _ticket) = schedule::ticket();
                    let budget = retry.budget();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let mut probe = Some(Box::pin(async { rx.await.unwrap() }));
                    let mut completed = None;
                    if failed {
                        tx.send(Err::<(), _>("unreachable")).unwrap();
                    }
                    {
                        let pause =
                            wait_for_read(&mut probe, &mut completed, true, &budget, true, end);
                        tokio::pin!(pause);
                        assert!(pause.as_mut().poll(&mut cx).is_pending());
                        if click {
                            retry.request();
                        } else {
                            retry.message();
                        }
                        assert!(matches!(
                            pause.poll(&mut cx),
                            Poll::Ready(ReadWake::Requested)
                        ));
                    }
                    assert_eq!(probe.is_some(), !failed);
                    assert!(completed.is_none());
                }
            }
        });
    }

    #[test]
    fn timed_reads_keep_the_echo_and_ignore_requests_already_in_progress() {
        use std::task::{Context, Waker};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut cx = Context::from_waker(Waker::noop());
            let (mut retry, _ticket) = schedule::ticket();
            let budget = retry.budget();
            let mut probe = Some(std::future::pending::<super::Res<()>>());
            let mut completed = None;
            let now = tokio::time::Instant::now();
            let expired = wait_for_read(&mut probe, &mut completed, true, &budget, true, now).await;
            assert!(matches!(expired, ReadWake::Elapsed));
            assert!(probe.is_some());
            retry.request();
            let end = tokio::time::Instant::now() + Duration::from_secs(14);
            let manual = wait_for_read(&mut probe, &mut completed, true, &budget, false, end);
            tokio::pin!(manual);
            assert!(manual.poll(&mut cx).is_pending());
        });
    }

    #[test]
    fn a_ready_echo_precedes_a_request_but_needs_a_current_record() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (mut retry, _ticket) = schedule::ticket();
            let budget = retry.budget();
            retry.request();
            for current in [false, true] {
                let mut probe = Some(std::future::ready(Ok(7)));
                let mut completed = None;
                let end = tokio::time::Instant::now() + Duration::from_secs(14);
                let result =
                    wait_for_read(&mut probe, &mut completed, current, &budget, true, end).await;
                assert!(probe.is_none());
                if current {
                    assert!(matches!(result, ReadWake::Echo(7)));
                    assert!(completed.is_none());
                } else {
                    assert!(matches!(result, ReadWake::Requested));
                    assert_eq!(completed, Some(Ok(7)));
                }
            }
        });
    }

    #[test]
    fn idle_reads_include_lookup_time_and_keep_longer_backoffs() {
        let start = tokio::time::Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        assert_eq!(next_read(start, at(4), super::IDLE_READ_INTERVAL), at(14));
        assert_eq!(next_read(start, at(11), super::IDLE_READ_INTERVAL), at(14));
        assert_eq!(next_read(start, at(17), super::IDLE_READ_INTERVAL), at(17));
        assert_eq!(next_read(start, at(4), Duration::ZERO), at(4));
    }

    #[test]
    fn only_admitted_dials_spend_the_retry_and_search_limits() {
        let mut probes = ProbeBudget::default();
        let full = || Ok(None::<()>);
        let ready = || Ok(Some(()));
        for _ in 0..3 {
            assert_eq!(probes.start(7, full), Ok(None));
            assert!(probes.can_retry());
        }
        assert_eq!(probes.start(7, ready), Ok(Some(())));
        assert_eq!(probes.start(7, full), Ok(None));
        assert_eq!(probes.start(7, ready), Ok(Some(())));
        assert!(!probes.can_retry());
        assert_eq!(probes.start::<()>(7, || panic!()), Err("route limit"));

        assert_eq!(probes.start(8, full), Ok(None));
        assert_eq!(probes.sequence, Some(8));
        assert_eq!(probes.start(8, ready), Ok(Some(())));
        assert!(!probes.can_retry());
        assert_eq!(probes.start::<()>(9, || panic!()), Err("route limit"));
    }
}
