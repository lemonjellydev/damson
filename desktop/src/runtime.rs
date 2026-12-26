//! Serial ownership of the open profile and its connections. The window
//! exchanges bounded commands and events without blocking on storage or I/O.
mod audio;
mod devices;
mod media;
mod playback;
use audio::Port;
mod delivery;
mod drafts;
mod files;
pub(crate) use files::measure;
#[cfg(not(windows))]
mod keychain;
#[cfg(windows)]
mod win32;
#[cfg(windows)]
use win32::keys as keychain;
#[cfg(windows)]
pub(crate) use win32::{downloads, window_error};

/// Where the browser puts files.
#[cfg(not(windows))]
pub(crate) fn downloads() -> Option<std::path::PathBuf> {
    let home = std::env::home_dir().filter(|home| home.is_absolute())?;
    Some(home.join("Downloads"))
}
mod network;
mod profile;
mod search;
mod vault;

use crate::link::*;
use damson_core::{MessageKey, history::Key, sqlite::Cursor};
use damson_transport::{
    Session,
    pairing::{self, Contact},
};
use delivery::{Check, Queue, problem};
use network::{Dial, Offer, deadline};
use profile::{Catalog, Opened};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

pub struct Handle {
    pub(crate) audio: Port,
    commands: SyncSender<Ask>,
    events: Receiver<Tell>,
}

impl Handle {
    pub fn send(&self, ask: Ask) -> Result<(), ()> {
        self.audio.submit(&self.commands, ask)
    }
    pub fn try_recv(&self) -> Result<Tell, TryRecvError> {
        self.events.try_recv()
    }
}

struct Output {
    audio: Port,
    events: SyncSender<Tell>,
    wake: Box<dyn Fn() + Send>,
}
impl Output {
    fn emit(&self, event: Tell) {
        if self.events.send(event).is_ok() {
            (self.wake)();
        }
    }
}

pub fn start(wake: impl Fn() + Send + 'static) -> Handle {
    let (commands, rx) = mpsc::sync_channel(64);
    let (tx, events) = mpsc::sync_channel(64);
    let audio = Port::default();
    let device = audio.clone();
    thread::spawn(move || {
        let output = Output {
            audio: device,
            events: tx,
            wake: Box::new(wake),
        };
        #[cfg(windows)]
        let root = win32::root();
        #[cfg(target_os = "macos")]
        let root = std::env::home_dir().map(|dir| dir.join("Library/Application Support/Damson"));
        #[cfg(not(any(windows, target_os = "macos")))]
        let root: Option<std::path::PathBuf> = None;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(root.as_deref(), rx, &output)
        }));
        output.audio.close();
        if result.is_ok() {
            output.emit(Tell::Stopped);
        } else {
            // The window must be woken after disconnect to detect worker failure.
            drop(output.events);
            (output.wake)();
        }
    });
    Handle {
        commands,
        events,
        audio,
    }
}

fn run(root: Option<&Path>, rx: Receiver<Ask>, out: &Output) {
    let load = || {
        root.ok_or(ProfileProblem::StorageUnavailable)
            .and_then(|p| Catalog::load(p.to_owned()))
    };
    let mut catalog = load();
    out.emit(Tell::Profiles(
        catalog.as_ref().map(Catalog::list).unwrap_or_default(),
    ));
    if let Err(e) = &catalog {
        out.emit(Tell::NotOpened(*e));
    }
    let (id, opened) = loop {
        let Ok(ask) = rx.recv() else { return };
        if ask == Ask::Shutdown {
            return;
        }
        if catalog.is_err() {
            catalog = load();
        }
        let result = match &mut catalog {
            Ok(c) => match ask {
                Ask::OpenProfile(id) => c.open(id).map(|p| (id, p)),
                Ask::CreateProfile(name) => c.create(name.trim()),
                _ => continue,
            },
            Err(e) => Err(*e),
        };
        match result {
            Ok(open) => break open,
            Err(e) => out.emit(Tell::NotOpened(e)),
        }
    };
    let Ok(catalog) = catalog else { return };
    out.emit(Tell::Appearance(opened.appearance()));
    out.emit(Tell::Opened(opened.profile(id)));
    let mut worker = Worker::new(opened, &catalog.root, out);
    out.emit(Tell::Connection(Connection::Online));
    worker.chats();
    let mut delay = Duration::ZERO;
    loop {
        match rx.recv_timeout(delay) {
            Ok(Ask::Shutdown) => {
                worker.leave_call();
                worker.finish_closing();
                // Persist verification before a locked history can delay shutdown.
                if worker.profile.close().is_err() {
                    for (i, _) in worker
                        .profile
                        .friends()
                        .iter()
                        .enumerate()
                        .filter(|(_, f)| f.verified)
                    {
                        out.emit(Tell::NoHistory {
                            chat: ChatId(i as u64),
                            why: Problem::StorageUnavailable,
                        });
                    }
                }
                worker.finish_drafts();
                worker.finish_files();
                break;
            }
            Err(RecvTimeoutError::Disconnected) => {
                worker.leave_call();
                worker.finish_closing();
                worker.finish_drafts();
                worker.finish_files();
                break;
            }
            Ok(ask) => worker.command(ask),
            Err(RecvTimeoutError::Timeout) => {}
        }
        let disk = worker.poll_files();
        delay = worker.poll();
        if worker.pump_audio() || disk {
            delay = delay.min(Duration::from_millis(2));
        }
        if worker.advance_search() {
            delay = Duration::ZERO;
        }
    }
}

struct ReceiveFailure {
    // Only an uncertain write can be reconciled by looking up its key.
    // On a conflict, the stored row belongs to a different message.
    check: Option<Key>,
    earlier: bool,
    opened: bool,
}

struct Talk {
    files: files::Transfers,
    session: Option<Session>,
    listener: Option<Offer>,
    dial: Option<Dial>,
    retry: Instant,
    last: Option<RowId>,
    paged: bool,
    older: Option<Cursor>,
    unread: VecDeque<RowId>,
    sending: Option<MessageKey>,
    queued: VecDeque<MessageKey>,
    queue: Queue,
    retry_text: Option<delivery::Retry>,
    checking: Option<Check>,
    saved: Option<Ticket>,
    failed_receive: Option<ReceiveFailure>,
    reconnecting: bool,
}
impl Talk {
    fn viewed(&mut self) {
        if let Some(failure) = &mut self.failed_receive {
            failure.opened = true;
        }
    }

    fn missed(&mut self, key: Key, uncertain: bool) {
        // Keep one bounded warning even if several saves fail before the
        // chat is opened. Recovering the latest row cannot explain the rest.
        let earlier = self
            .failed_receive
            .as_ref()
            .is_some_and(|f| f.earlier || f.check != Some(key));
        self.failed_receive = Some(ReceiveFailure {
            check: uncertain.then_some(key),
            earlier,
            opened: false,
        });
    }

    fn resolves_failure(&self, key: Key, is_new: bool) -> bool {
        self.failed_receive.as_ref().is_some_and(|failure| {
            (!failure.earlier && failure.check == Some(key)) || (failure.opened && is_new)
        })
    }

    fn new() -> Self {
        Self {
            files: files::Transfers::default(),
            session: None,
            listener: None,
            dial: None,
            retry: Instant::now(),
            last: None,
            paged: false,
            older: None,
            unread: VecDeque::new(),
            sending: None,
            queued: VecDeque::new(),
            queue: Queue::Ready,
            retry_text: None,
            checking: None,
            saved: None,
            failed_receive: None,
            reconnecting: false,
        }
    }
}

/// Allow for durable writes when a receipt and a reply precede a disconnect.
/// Checked between events, so continuous input cannot hold up pairing indefinitely.
const REPAIR_BUDGET: Duration = Duration::from_millis(100);

struct Worker<'a> {
    root: &'a Path,
    profile: Opened,
    media: Option<media::Media>,
    incoming_id: u64,
    device_fault: bool,
    draining: Option<media::Closing>,
    search: Option<search::Search>,
    out: &'a Output,
    talks: Vec<Talk>,
    online: bool,
    offer: Option<Offer>,
    joining: Option<(Ticket, Dial)>,
    request_id: u64,
    turn: usize,
}

impl<'a> Worker<'a> {
    fn new(profile: Opened, root: &'a Path, out: &'a Output) -> Self {
        let mut worker = Self {
            profile,
            media: None,
            incoming_id: 0,
            device_fault: false,
            draining: None,
            search: None,
            root,
            out,
            talks: Vec::new(),
            online: true,
            offer: None,
            joining: None,
            request_id: 0,
            turn: 0,
        };
        for i in 0..worker.profile.friends().len() {
            let id = ChatId(i as u64);
            let mut talk = Talk::new();
            if worker.profile.friend(id).bond.is_some() {
                worker.load_draft(id);
                match worker
                    .profile
                    .history
                    .ordered_page(worker.profile.friend(id).peer, None)
                {
                    Ok(page) => talk.last = page.rows.last().map(|r| RowId(r.0)),
                    Err(e) => out.emit(Tell::NoHistory {
                        chat: id,
                        why: problem(e),
                    }),
                }
            }
            worker.talks.push(talk);
            worker.reload_queue(i);
        }

        worker.report_contact_limit();
        worker
    }

    fn report_contact_limit(&self) {
        if self.profile.friends().len() == profile::MAX_FRIENDS {
            self.out.emit(Tell::ContactLimit(profile::MAX_FRIENDS));
        }
    }

    fn chats(&self) {
        let mut list = Vec::new();
        for (i, f) in self.profile.friends().iter().enumerate() {
            let Some(bond) = f.bond else { continue };
            let t = &self.talks[i];
            let presence = if bond != Bond::Friend {
                Presence::Offline
            } else if t.session.is_some() {
                Presence::Online
            } else if self.online && t.reconnecting {
                Presence::Reconnecting
            } else {
                Presence::Offline
            };
            list.push(Chat {
                id: ChatId(i as u64),
                name: f.display().to_owned(),
                given: f.name.clone(),
                bond,
                presence,
                playing: None,
                status: String::new(),
                verified: f.verified,
                typing: false,
                unread: t.unread.len() as u32,
            });
        }
        list.sort_by_key(|chat| std::cmp::Reverse(self.talks[chat.id.0 as usize].last));
        self.out.emit(Tell::Chats(list));
    }

    fn command(&mut self, ask: Ask) {
        let chat = match &ask {
            Ask::Open(id)
            | Ask::Older(id)
            | Ask::Compare(id)
            | Ask::Reconnect(id)
            | Ask::Search { chat: id, .. }
            | Ask::KeepDraft { chat: id, .. }
            | Ask::Send { chat: id, .. }
            | Ask::SendFile { chat: id, .. }
            | Ask::StopFile { chat: id, .. }
            | Ask::AnswerFile { chat: id, .. }
            | Ask::Seen { chat: id, .. }
            | Ask::Verify { chat: id, .. } => Some(*id),
            _ => None,
        };
        if let Some(id) = chat {
            let Some(bond) = self
                .profile
                .friends()
                .get(id.0 as usize)
                .and_then(|f| f.bond)
            else {
                return;
            };
            if bond != Bond::Friend {
                match ask {
                    Ask::Compare(_) | Ask::Reconnect(_) => return,
                    Ask::Verify { chat, .. } => {
                        self.out.emit(Tell::Verification {
                            chat,
                            result: Err(Problem::NotConnected),
                        });
                        return;
                    }
                    Ask::SendFile { chat, ticket, .. } => {
                        self.out.emit(Tell::FileRefused {
                            chat,
                            ticket,
                            why: FileProblem::NotConnected,
                        });
                        return;
                    }
                    Ask::AnswerFile { .. } | Ask::StopFile { .. } => return,
                    Ask::Send { chat, ticket, .. } => {
                        self.out.emit(Tell::Refused {
                            chat,
                            ticket,
                            why: Problem::NotConnected,
                        });
                        return;
                    }
                    _ => {}
                }
            }
        }
        match ask {
            Ask::Manage {
                chat,
                ticket,
                change,
            } => {
                // A failed hang-up can drain buffered messages. Resolve the
                // contact change first so revocation can interrupt the stream.
                let revoking = matches!(change, Management::Block | Management::Remove);
                let result = self.profile.manage(chat, change);
                if self
                    .profile
                    .friends()
                    .get(chat.0 as usize)
                    .is_some_and(|f| !f.can_connect())
                {
                    self.disconnect(chat.0 as usize);
                    self.retire_queue(chat, result.is_ok());
                } else if revoking
                    && let Some(m) = self.media.as_ref().filter(|m| m.state.chat == chat)
                {
                    self.end_call(m.state.id);
                }
                self.refresh_requests();
                self.chats();
                self.out.emit(Tell::Managed {
                    chat,
                    ticket,
                    result,
                });
            }
            Ask::Search { chat, ticket, text } => self.start_search(chat, ticket, text),
            Ask::SendFile { chat, ticket, path } => self.select_file(chat, ticket, path),
            Ask::AnswerFile {
                chat,
                offer,
                answer,
            } => self.answer_file(chat, offer, answer),
            Ask::StopFile { chat, row } => self.stop_file(chat, row),
            Ask::SetAppearance { ticket, value } => {
                let result = self.profile.set_appearance(value);
                self.out.emit(Tell::AppearanceSaved { ticket, result });
            }
            Ask::GoOnline | Ask::GoOffline => {
                self.online = ask == Ask::GoOnline;
                if !self.online {
                    self.leave_call();
                    self.revoke();
                    if let Some((ticket, mut dial)) = self.joining.take() {
                        dial.cancel();
                        drop(dial);
                        self.out.emit(Tell::Joined {
                            ticket,
                            result: Err(CodeProblem::Stopped),
                        });
                    }
                }
                for i in 0..self.talks.len() {
                    if !self.online {
                        self.disconnect(i);
                    }
                    self.talks[i].retry = Instant::now();
                }
                self.out.emit(Tell::Connection(if self.online {
                    Connection::Online
                } else {
                    Connection::Offline
                }));
                self.chats();
            }
            Ask::Reconnect(id) if self.online => {
                let t = &mut self.talks[id.0 as usize];
                t.retry = Instant::now();
                t.retry_text = None;
                t.reconnecting = t.session.is_none();
                self.reload_queue(id.0 as usize);
                self.chats();
            }
            Ask::Open(id) => {
                self.talks[id.0 as usize].viewed();
                self.reload_queue(id.0 as usize);
                self.recheck(id);
                self.page(id, false);
            }
            Ask::Older(id) => self.page(id, true),
            Ask::Seen { chat, through } => {
                let talk = &mut self.talks[chat.0 as usize];
                talk.viewed();
                let items = &mut talk.unread;
                let before = items.len();
                items.retain(|row| *row > through);
                if items.len() != before {
                    self.chats();
                }
            }
            Ask::KeepDraft {
                chat,
                ticket,
                text,
                sending,
            } => self.keep_draft(chat, ticket, text, sending),
            Ask::Send { chat, ticket, text } => self.send(chat, ticket, text),
            Ask::Call { chat, ticket } => self.call(chat, ticket),
            Ask::AnswerCall(id) => self.answer_call(id),
            Ask::SetVoice { call, voice } => self.set_voice(call, voice),
            Ask::EndCall(id) => self.end_call(id),
            Ask::Invite => self.invite(),
            Ask::Revoke => self.revoke(),
            Ask::Join { ticket, code } => {
                let dial = if !self.online || self.joining.is_some() {
                    Err(CodeProblem::NotConnected)
                } else if code.len() > pairing::MAX_CODE_BYTES {
                    Err(CodeProblem::NotValid)
                } else {
                    Dial::new(&code.replace(' ', ""), &self.profile.identity)
                };
                match dial {
                    Ok(dial) => self.joining = Some((ticket, dial)),
                    Err(why) => self.out.emit(Tell::Joined {
                        ticket,
                        result: Err(why),
                    }),
                }
            }
            Ask::StopJoining { ticket } => {
                if let Some((current, dial)) = &mut self.joining
                    && ticket == *current
                {
                    dial.cancel();
                }
            }
            Ask::Answer { request, accept } => {
                let result = self.offer.as_mut().ok_or(Answered::Gone).and_then(|o| {
                    o.answer(request, accept, self.profile.friends(), |id| {
                        self.talks[id.0 as usize].session.is_some()
                    })
                });
                let how = match result {
                    Ok(contact) => self
                        .connect(contact, None)
                        .map(Answered::Accepted)
                        .unwrap_or(Answered::Uncertain),
                    Err(how) => how,
                };
                self.out.emit(Tell::Answered { request, how });
                if let Some(offer) = &self.offer {
                    self.out.emit(Tell::Requests(offer.requests()));
                }
            }
            Ask::Compare(chat) => self.out.emit(Tell::Comparison {
                chat,
                value: vault::hex(&self.profile.friend(chat).local[..]),
            }),
            Ask::Verify { chat, value } => {
                let result = self.profile.verify(chat, &value.replace(' ', ""));
                let result = result.map_err(|e| match e {
                    ProfileProblem::DiskFull => Problem::DiskFull,
                    ProfileProblem::KeysUnavailable => Problem::KeysUnavailable,
                    _ => Problem::StorageUnavailable,
                });
                self.chats();
                self.out.emit(Tell::Verification { chat, result });
            }
            Ask::Reconnect(_) | Ask::Shutdown | Ask::CreateProfile(_) | Ask::OpenProfile(_) => {}
        }
    }
    fn invite(&mut self) {
        self.revoke();
        if self.online
            && let Ok(mut offer) = Offer::new(&self.profile.identity)
            && let Ok(code) = offer.code()
        {
            self.offer = Some(offer);
            self.out.emit(Tell::Invitation(Some(Invitation {
                code,
                expires: network::now() + pairing::LIFETIME.as_secs() as i64,
            })));
        } else {
            self.out.emit(Tell::NoInvitation(Problem::NotConnected));
        }
    }
    fn revoke(&mut self) {
        if self.offer.take().is_some() {
            self.out.emit(Tell::Requests(Vec::new()));
            self.out.emit(Tell::Invitation(None));
        }
    }

    fn connect(&mut self, contact: Contact, known: Option<ChatId>) -> Result<ChatId, CodeProblem> {
        let (id, replacement) = if let Some(id) = known {
            if !self.profile.friend(id).can_connect()
                || self.profile.friend(id).public != contact.public_key()
            {
                return Err(CodeProblem::Uncertain);
            }
            (id, None)
        } else {
            if network::blocked(self.profile.friends(), contact.public_key()) {
                return Err(CodeProblem::Blocked);
            }
            if !profile::has_room_for(self.profile.friends(), contact.public_key()) {
                return Err(CodeProblem::ContactLimit);
            }
            // The requester learns the inviter's key only after approval.
            if let Some(i) = self
                .profile
                .friends()
                .iter()
                .position(|f| f.public == contact.public_key())
            {
                // Check for a queued close without waiting for more input.
                // Keep the existing connection if the result is inconclusive.
                let until = Instant::now() + REPAIR_BUDGET;
                while self.talks[i].session.is_some() {
                    if Instant::now() >= until || !self.receive(i) {
                        return Err(CodeProblem::AlreadyConnected);
                    }
                }
            }
            let staged = self.profile.stage(&contact);
            // A new pending entry can be installed before a sync failure.
            if self.talks.len() < self.profile.friends().len() {
                self.report_contact_limit();
            }
            self.talks
                .resize_with(self.profile.friends().len(), Talk::new);
            let Ok((id, replacement)) = staged else {
                self.chats();
                return Err(CodeProblem::Uncertain);
            };
            if replacement.is_some() {
                self.disconnect(id.0 as usize);
                self.chats();
            } else {
                self.talks[id.0 as usize] = Talk::new();
            }
            (id, replacement)
        };
        let session = contact
            .start_chat(self.profile.friend(id).peer, deadline())
            .map_err(|_| CodeProblem::Uncertain)?;
        let prior = replacement
            .as_ref()
            .map(|_| self.profile.friend(id).route.clone());
        let activation = self.profile.activate(id, replacement);
        if prior.is_some_and(|route| route != self.profile.friend(id).route) {
            self.retire_queue(id, activation.is_ok());
        }
        self.reload_queue(id.0 as usize);
        self.refresh_requests();
        if activation.is_err() {
            self.chats();
            return Err(CodeProblem::Uncertain);
        }
        let talk = &mut self.talks[id.0 as usize];
        talk.session = Some(session);
        talk.listener = None;
        talk.dial = None;
        talk.reconnecting = false;
        self.chats();
        Ok(id)
    }

    fn refresh_requests(&mut self) {
        if let Some(offer) = &mut self.offer
            && offer.refresh(&mut self.request_id, self.profile.friends())
        {
            self.out.emit(Tell::Requests(offer.requests()));
        }
    }

    fn reconnect(&mut self, i: usize) {
        let t = &mut self.talks[i];
        let id = ChatId(i as u64);
        let f = self.profile.friend(id);
        if !f.can_connect() {
            return;
        }
        if let Some(offer) = &mut t.listener {
            if !offer.live() {
                t.listener = None;
                return;
            }
            if let Ok(contact) = offer.resume(&f.public) {
                t.listener = None;
                let _ = self.connect(contact, Some(id));
            }
        } else if let Some(job) = &mut t.dial {
            if let Some(result) = job.poll() {
                t.dial = None;
                t.retry = Instant::now() + Duration::from_secs(2);
                if let Ok(contact) = result {
                    let _ = self.connect(contact, Some(id));
                }
            }
        } else if Instant::now() >= t.retry {
            t.retry = Instant::now() + Duration::from_secs(1);
            // Give each pair exactly one listener, independent of who invited whom.
            if self.profile.identity.public_key() < f.public.as_slice() {
                t.listener = Offer::publish(self.root, &self.profile.identity, f).ok();
            } else {
                t.dial = Dial::reconnect(self.root, &self.profile.identity, f);
            }
            if t.reconnecting && t.dial.is_none() {
                t.reconnecting = false;
                self.chats();
            }
        }
    }

    fn poll(&mut self) -> Duration {
        let mut checking = self.profile.retry_trust_reset();
        for i in 0..self.talks.len() {
            if self.talks[i].checking.is_some() {
                self.retry_check(ChatId(i as u64));
                checking |= self.talks[i].checking.is_some();
            }
            // Temporary storage errors can clear even while the friend or
            // this profile is offline. A damaged record stays paused.
            if let Queue::Retry(when, _) = self.talks[i].queue {
                if Instant::now() >= when {
                    self.reload_queue(i);
                }
                checking |= matches!(self.talks[i].queue, Queue::Retry(..));
            }
        }
        if !self.online {
            return Duration::from_secs(if checking { 1 } else { 60 });
        }
        if let Some(offer) = &mut self.offer {
            if !offer.live() {
                self.revoke();
            } else if offer.poll(&mut self.request_id, self.profile.friends()) {
                self.out.emit(Tell::Requests(offer.requests()));
            }
        }
        if let Some((ticket, dial)) = &mut self.joining {
            let ticket = *ticket;
            let asked = dial.asked();
            if let Some(result) = dial.poll() {
                self.joining = None;
                let result = result.and_then(|contact| self.connect(contact, None));
                self.out.emit(Tell::Joined { ticket, result });
            } else if !asked && dial.asked() {
                self.out.emit(Tell::Asked { ticket });
            }
        }
        let count = self.talks.len();
        let mut active = false;
        // Give reconnects a turn even when another chat has continuous traffic.
        let budget = Instant::now() + Duration::from_millis(5);
        for _ in 0..count {
            let i = self.turn % count;
            self.turn = i + 1;
            if self.talks[i].session.is_some() {
                // Incoming file progress must not starve queued text.
                let received = self.receive(i);
                if self.dispatch(i) || received {
                    return Duration::ZERO;
                }
                active = true;
            } else {
                self.reconnect(i);
                active |= self.talks[i].session.is_some();
            }
            if Instant::now() >= budget {
                return Duration::ZERO;
            }
        }
        if active
            || self.joining.is_some()
            || self.offer.is_some()
            || self.talks.iter().any(|t| t.dial.is_some())
        {
            Duration::from_millis(32)
        } else if count > 0 {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(60)
        }
    }
}
