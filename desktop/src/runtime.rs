//! Serial ownership of the open profile and its connections. The window
//! exchanges bounded commands and events without blocking on storage or I/O.
pub(crate) mod agenthub;
mod approval;
mod audio;
mod devices;
mod media;
mod playback;
mod screen;
use audio::Port;
mod delivery;
mod drafts;
mod files;
pub(crate) use files::Selection;
#[cfg(test)]
pub(crate) use files::measure;
#[cfg(not(windows))]
mod keychain;
#[cfg(windows)]
mod win32;
#[cfg(windows)]
pub(crate) use files::decoder::{
    clips_supported, finish_previews, prepare_previews, previews_supported,
};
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
mod portraits;
mod profile;
mod recovery;
mod registry;
pub(crate) mod routing;
mod search;
mod social;
mod speech;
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
    pub(crate) authority: agenthub::Authority,
    pub(crate) audio: Port,
    commands: SyncSender<Ask>,
    events: Receiver<Tell>,
}

impl Handle {
    pub fn send(&self, ask: Ask) -> Result<(), ()> {
        self.authority
            .submit(ask, |ask| self.audio.submit(&self.commands, ask))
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

fn profile_root() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    return win32::root();
    #[cfg(target_os = "macos")]
    return std::env::home_dir().map(|dir| dir.join("Library/Application Support/Damson"));
    #[cfg(not(any(windows, target_os = "macos")))]
    None
}

/// Check the private directory before the window offers to send a caption
/// or file. The worker repeats this with the active profile's actual root.
pub(crate) fn attachment(path: &Path) -> Result<Selection, crate::link::FileProblem> {
    let root = profile_root().ok_or(crate::link::FileProblem::Read)?;
    files::attachment(&root, path)
}

pub fn start(wake: impl Fn() + Send + 'static, links: Option<routing::Links>) -> Handle {
    let handle = tokio::runtime::Handle::current();
    let (commands, rx) = mpsc::sync_channel(64);
    let (tx, events) = mpsc::sync_channel(64);
    let audio = Port::default();
    let device = audio.clone();
    thread::spawn(move || {
        let _entered = handle.enter();
        let output = Output {
            audio: device,
            events: tx,
            wake: Box::new(wake),
        };
        let root = profile_root();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(root.as_deref(), rx, &output, links)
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
        authority: Default::default(),
        commands,
        events,
        audio,
    }
}

fn run(root: Option<&Path>, rx: Receiver<Ask>, out: &Output, links: Option<routing::Links>) {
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
    // Apply the stored microphone policy before the window can start a call.
    out.audio.set_push_to_talk(
        opened
            .keys()
            .iter()
            .any(|entry| entry.action == crate::link::PUSH_TO_TALK && !entry.key.is_empty()),
    );
    out.emit(Tell::Appearance(opened.appearance()));
    out.emit(Tell::Opened(opened.profile(id)));
    out.emit(Tell::Status(opened.status().to_owned()));
    out.emit(Tell::Keys(opened.keys().to_vec()));
    out.emit(Tell::Media(opened.media_settings()));
    out.emit(Tell::Alerts(opened.alerts()));
    out.emit(Tell::Shares(opened.shares()));
    let mut worker = Worker::new(opened, &catalog.root, out);
    worker.routes = links.map(routing::Routes::new);
    if worker.routes.is_none() {
        worker.registry = Some(registry::Refresh::new(registry::source()));
    }
    out.emit(Tell::Connection(Connection::Online));
    worker.chats();
    if agenthub::managed() {
        worker.agent_state();
    }
    worker.incomplete(None);
    let mut delay = Duration::ZERO;
    loop {
        match rx.recv_timeout(delay) {
            final_command @ (Ok(Ask::Shutdown) | Err(RecvTimeoutError::Disconnected)) => {
                worker.clips.clear();
                worker.leave_call();
                let retired = worker.stop_pairing();
                worker.end_retries();
                worker.finish_closing();
                // Persist verification before a locked history can delay shutdown.
                if final_command.is_ok() && worker.profile.close().is_err() {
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
                for id in retired {
                    worker.retire_queue(id, true);
                }
                worker.finish_drafts();
                worker.finish_files();
                worker.finish_portraits();
                if worker.registry.take().is_some()
                    && let Some(routes) = worker.routes.take()
                {
                    drop(worker);
                    if tokio::runtime::Handle::current()
                        .block_on(routes.links.close())
                        .is_err()
                        && cfg!(debug_assertions)
                    {
                        eprintln!("A relay endpoint did not close in time.");
                    }
                }
                break;
            }
            Ok(ask) => worker.command(ask),
            Err(RecvTimeoutError::Timeout) => {}
        }
        // A voice block that is ready goes out ahead of the next file chunk.
        let talking = worker.pump_audio();
        let disk = worker.poll_files();
        let drawing = worker.poll_portraits();
        delay = worker.poll().min(worker.expire_access());
        if worker.clips.poll(out) {
            delay = delay.min(Duration::from_millis(8));
        }
        if talking || disk {
            delay = delay.min(Duration::from_millis(2));
        }
        if drawing {
            delay = delay.min(Duration::from_millis(16));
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
    recovery: Option<recovery::Recovery>,
    resuming: Option<recovery::Start>,
    routed: Option<network::Reconnect>,
    /// The user asked to reconnect while no relay job was running.
    requested: bool,
    // Allow extra arrivals for texts bunched together in transit.
    outgoing_text: delivery::TextPace<8>,
    incoming_text: delivery::TextPace<16>,
    rings: damson_transport::voice::RingHistory,
    files: files::Transfers,
    session: Option<Session>,
    listener: Option<Offer>,
    dial: Option<Dial>,
    retry: Instant,
    route_backoff: bool,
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
    route: Route,
    exchange: social::Exchange,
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
            recovery: None,
            resuming: None,
            routed: None,
            requested: false,
            outgoing_text: Default::default(),
            incoming_text: Default::default(),
            rings: Default::default(),
            files: files::Transfers::default(),
            session: None,
            listener: None,
            dial: None,
            retry: Instant::now(),
            route_backoff: false,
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
            route: Route::Ready,
            exchange: Default::default(),
        }
    }
}

/// Allow for durable writes when a receipt and a reply precede a disconnect.
/// Checked between events, so continuous input cannot hold up pairing indefinitely.
const REPAIR_BUDGET: Duration = Duration::from_millis(100);

struct Worker<'a> {
    portraits: portraits::Portraits,
    clips: files::decoder::Clips,
    commits: approval::Commitments,
    routes: Option<routing::Routes>,
    registry: Option<registry::Refresh>,
    root: &'a Path,
    access: agenthub::Access,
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
        let portraits = portraits::Portraits::open(&profile, root.to_owned(), portraits::HELPER);
        let mut worker = Self {
            portraits,
            clips: Default::default(),
            access: Default::default(),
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
            commits: Default::default(),
            routes: None,
            registry: None,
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
        if profile::contacts(self.profile.friends()) == profile::MAX_FRIENDS {
            self.out
                .emit(Tell::ContactLimit(Some(profile::MAX_FRIENDS)));
        }
    }

    fn chats(&self) {
        let mut list = Vec::new();
        for (i, f) in self.profile.friends().iter().enumerate() {
            let Some(bond) = f.bond else { continue };
            let t = &self.talks[i];
            let session = t.session.as_ref().filter(|_| bond == Bond::Friend);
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
                status: session
                    .map(Session::peer_status)
                    .unwrap_or_default()
                    .to_owned(),
                verified: f.verified,
                muted: f.muted,
                favorite: f.favorite,
                online_alert: f.online_alert,
                note: f.note.clone(),
                typing: session.is_some_and(Session::peer_typing),
                plain: session.is_some_and(|s| !s.supports_social()),
                face: 0,
                unread: t.unread.len() as u32,
                route: if bond == Bond::Friend {
                    t.route
                } else {
                    Route::Ready
                },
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
            | Ask::React { chat: id, .. }
            | Ask::Typing { chat: id, .. }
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
                if revoking
                    && self
                        .profile
                        .friends()
                        .get(chat.0 as usize)
                        .is_some_and(|f| f.bond.is_some())
                {
                    self.revoke_agent(chat);
                    self.withdraw(chat);
                }
                let previous = self
                    .profile
                    .friends()
                    .get(chat.0 as usize)
                    .filter(|f| revoking && f.can_connect())
                    .cloned();
                let result = self.profile.manage(chat, change);
                if self
                    .profile
                    .friends()
                    .get(chat.0 as usize)
                    .is_some_and(|f| !f.can_connect())
                {
                    self.disconnect(chat.0 as usize);
                    self.forget_portrait(chat);
                    self.retire_queue(chat, result.is_ok());
                    if result.is_ok()
                        && let Some(previous) = previous
                    {
                        self.retire_route(&previous);
                    }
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
            Ask::SendFile {
                chat,
                ticket,
                source,
            } => self.select_file(chat, ticket, source),
            Ask::AnswerFile {
                chat,
                offer,
                answer,
            } => self.answer_file(chat, offer, answer),
            Ask::StopFile { chat, row } => self.stop_file(chat, row),
            Ask::SetStatus { ticket, value } => {
                let result = self.profile.set_status(value);
                self.out.emit(Tell::StatusSaved { ticket, result });
            }
            Ask::SetMedia { ticket, value } => {
                let result = self.profile.set_media(value);
                self.out.emit(Tell::MediaSaved { ticket, result });
            }
            Ask::SetAlerts { ticket, value } => {
                let result = self.profile.set_alerts(value);
                self.out.emit(Tell::AlertsSaved { ticket, result });
            }
            Ask::SetShares { ticket, value } => {
                let result = self.profile.set_shares(value);
                self.out.emit(Tell::SharesSaved { ticket, result });
            }
            Ask::SetName { ticket, value } => {
                let result = self.profile.set_name(&value);
                self.out.emit(Tell::NameSaved { ticket, result });
            }
            Ask::SetPortrait { ticket, file } => self.choose_portrait(ticket, file),
            Ask::PlayClip {
                chat,
                row,
                play,
                muted,
            } => self.play_clip(chat, row, play, muted),
            Ask::SetClip {
                play,
                paused,
                muted,
            } => self.clips.set(play, paused, muted),
            Ask::SeekClip { play, to_ms } => self.clips.seek(play, to_ms),
            Ask::ClipShown { play, frame } => self.clips.shown(play, frame),
            Ask::CloseClip(play) => self.clips.close(play),
            Ask::Preview { chat, row } => self.read_picture(chat, row, None),
            Ask::Export { chat, row, folder } => self.read_picture(chat, row, Some(folder)),
            Ask::SetKeys { ticket, value } => {
                let result = self.profile.set_keys(value);
                self.out.emit(Tell::KeysSaved { ticket, result });
            }
            Ask::SetAppearance { ticket, value } => {
                let result = self.profile.set_appearance(value);
                self.out.emit(Tell::AppearanceSaved { ticket, result });
            }
            Ask::RefreshRelays => self.refresh_relays(true),
            Ask::ResumePairing(action) => self.resume_pairing(action),
            Ask::DismissPairing(row) => self.dismiss_pairing(row),
            Ask::GoOnline | Ask::GoOffline => {
                self.online = ask == Ask::GoOnline;
                if !self.online {
                    self.leave_call();
                    self.stop_refresh();
                    self.offline_pairing();
                    self.end_retries();
                    if let Some(routes) = &mut self.routes {
                        routes.pool.retire();
                    }
                }
                for i in 0..self.talks.len() {
                    if !self.online {
                        self.disconnect(i);
                    }
                    self.talks[i].retry_now();
                }
                self.out.emit(Tell::Connection(if self.online {
                    Connection::Online
                } else {
                    Connection::Offline
                }));
                self.chats();
                self.incomplete(None);
            }
            Ask::Reconnect(id) if self.online => {
                if self.routes.is_none() && self.registry.is_some() {
                    self.refresh_relays(true);
                }
                let t = &mut self.talks[id.0 as usize];
                t.retry_now();
                t.retry_text = None;
                t.reconnecting =
                    t.session.is_none() && (self.registry.is_none() || self.routes.is_some());
                if let Some(job) = t.routed.as_mut() {
                    job.request();
                } else {
                    t.requested = self.routes.is_some() && t.session.is_none();
                }
                self.reload_queue(id.0 as usize);
                self.chats();
            }
            Ask::Open(id) => {
                self.clips.open_chat(id);
                self.talks[id.0 as usize].viewed();
                self.reload_queue(id.0 as usize);
                self.recheck(id);
                self.page(id, false);
            }
            Ask::Agent(command) => self.agent_command(command),
            Ask::Hub(request) => self.agent_request(request),
            Ask::Older(id) => self.page(id, true),
            Ask::Seen { chat, through } => {
                let talk = &mut self.talks[chat.0 as usize];
                talk.viewed();
                let items = std::mem::take(&mut talk.unread);
                let (unread, mut read): (VecDeque<_>, VecDeque<_>) =
                    items.into_iter().partition(|row| *row > through);
                talk.unread = unread;
                if !read.is_empty() {
                    let read = read.make_contiguous();
                    read.sort_unstable_by(|a, b| b.cmp(a));
                    self.note_read(chat, read);
                    self.chats();
                }
            }
            Ask::KeepDraft {
                chat,
                ticket,
                text,
                sending,
            } => self.keep_draft(chat, ticket, text, sending),
            Ask::Send {
                chat,
                ticket,
                text,
                answers,
            } => self.send(chat, ticket, text, answers),
            Ask::React { chat, row, smiley } => self.react(chat, row, smiley),
            Ask::Typing { chat, on } => self.typing(chat, on),
            Ask::Call { chat, ticket } => self.call(chat, ticket),
            Ask::AnswerCall(id) => self.answer_call(id),
            Ask::SetVoice { call, voice } => self.set_voice(call, voice),
            Ask::EndCall(id) => self.end_call(id),
            Ask::StartSharing { call, .. }
            | Ask::StopSharing(call)
            | Ask::WatchScreen { call, .. }
            | Ask::ScreenShown { call, .. } => self.control_screen(call, ask),
            Ask::Invite => self.invite(),
            Ask::StopInviting => self.stop_inviting(),
            Ask::Revoke => self.revoke(),
            Ask::Join { ticket, code } => self.join(ticket, code),
            Ask::StopJoining { ticket } => self.cancel_join(ticket),
            Ask::Answer { request, accept } => self.answer(request, accept),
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
    fn refresh_requests(&mut self) {
        if let Some(offer) = &mut self.offer
            && offer.refresh(&mut self.request_id, self.profile.friends())
        {
            self.out.emit(Tell::Requests(offer.requests()));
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
        self.poll_relays();
        self.poll_pairing();
        let count = self.talks.len();
        let mut active = false;
        let mut wake = Instant::now() + Duration::from_millis(32);
        // Give reconnects a turn even when another chat has continuous traffic.
        let budget = Instant::now() + Duration::from_millis(5);
        for _ in 0..count {
            let i = self.turn % count;
            self.turn = i + 1;
            if self.talks[i].session.is_some() {
                // Use the time before polling. A turn that came due during
                // the poll should wake the worker immediately.
                let now = Instant::now();
                // Incoming file progress must not starve queued text.
                let received = if self.talks[i].incoming_text.resume(now).is_some() {
                    // Call timeouts still apply while this stream is paused.
                    !self.check_call(i)
                } else {
                    self.receive(i)
                };
                // The profile belongs only to a currently authorized session.
                // Keep it independent of the text and file queues.
                if self.show_profile(i).is_err() || self.exchange(i).is_err() {
                    self.disconnect(i);
                    return Duration::ZERO;
                }
                if self.dispatch(i) || received {
                    return Duration::ZERO;
                }
                let t = &self.talks[i];
                if let Some(at) = t.incoming_text.resume(now) {
                    wake = wake.min(at);
                }
                if !t.queued.is_empty()
                    && t.sending.is_none()
                    && let Some(at) = t.outgoing_text.resume(now)
                {
                    wake = wake.min(at);
                }
                active = true;
            } else {
                self.reconnect(i, Instant::now());
                active |= self.talks[i].session.is_some();
            }
            if Instant::now() >= budget {
                return Duration::ZERO;
            }
        }
        if active
            || self
                .registry
                .as_ref()
                .is_some_and(registry::Refresh::checking)
            || self.commits.active()
            || self.routes.as_ref().is_some_and(|r| r.creating.is_some())
            || self.joining.is_some()
            || self.offer.is_some()
            || self
                .talks
                .iter()
                .any(|t| t.dial.is_some() || t.resuming.is_some())
        {
            wake.saturating_duration_since(Instant::now())
        } else if count > 0 {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(60)
        }
    }
}
