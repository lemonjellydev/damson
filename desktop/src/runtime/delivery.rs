//! Derive every displayed delivery status from the current attempt and
//! authenticated storage. Reconciliation is a read, never another send.
use super::{Talk, Worker, deadline, profile::Store, social};
use crate::link::*;
use damson_core::{
    MessageError, MessageKey,
    history::{Content, Entry, FileStatus, Key},
    sqlite::Error,
};
use damson_transport::{Event, ProfileEvent, ReceiveError, SocialEvent};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub(super) fn problem(e: Error) -> Problem {
    match e {
        Error::Unavailable => Problem::KeysUnavailable,
        Error::DamagedRecord | Error::MismatchedReceipt | Error::MissingOutgoing => {
            Problem::DamagedRecord
        }
        Error::InvalidStore | Error::WrongProfile | Error::IncompleteStore => {
            Problem::IncompleteHistory
        }
        Error::NewerSchema => Problem::NewerHistory,
        Error::OlderSchema => Problem::OlderHistory,
        e if e.disk_full() => Problem::DiskFull,
        e if e.busy() => Problem::StorageBusy,
        _ => Problem::StorageUnavailable,
    }
}
fn reason(e: MessageError<Error>) -> Problem {
    match e {
        MessageError::Storage(e) => problem(e),
        MessageError::Empty => Problem::Empty,
        MessageError::TooLong => Problem::TooLong,
        MessageError::IdConflict => Problem::DamagedRecord,
    }
}
pub(super) struct Check {
    key: Key,
    pub(super) ticket: Ticket,
    pub(super) draft: Option<super::drafts::Pending>,
    text: Zeroizing<String>,
    why: Problem,
    next: Instant,
}

impl Check {
    pub(super) fn new(key: Key, ticket: Ticket, text: String, why: Problem) -> Self {
        Self {
            key,
            ticket,
            text: Zeroizing::new(text),
            why,
            next: Instant::now(),
            draft: None,
        }
    }
}

// Carry the time charged for recent texts across reconnects. A worker can
// service other friends and outgoing audio while this chat waits its turn.
#[derive(Default)]
pub(super) struct TextPace<const BURST: u32> {
    finish: Option<Instant>,
}

impl<const BURST: u32> TextPace<BURST> {
    const TURN: Duration = Duration::from_millis(10);

    pub(super) fn charge(&mut self, now: Instant, bytes: usize) {
        // Even a maximum-size text costs at most one 20 ms audio block.
        const BYTES_PER_TURN: usize = 32 * 1024;
        const _: () = assert!(damson_core::MAX_TEXT_BYTES <= 2 * BYTES_PER_TURN);
        let turns = bytes.div_ceil(BYTES_PER_TURN).max(1) as u32;
        let finish = self.finish.unwrap_or(now).max(now) + Self::TURN * turns;
        // Pairing can drain several buffered texts without pausing. Limit
        // the next wait to two turns even after that drain.
        self.finish = Some(finish.min(now + Self::TURN * (BURST + 1)));
    }

    #[cfg(test)]
    pub(super) fn charged(&self) -> bool {
        self.finish.is_some()
    }

    pub(super) fn resume(&self, now: Instant) -> Option<Instant> {
        // Admit a text before charging its size. Reserve one turn of
        // the burst for that text, even when its size is still unknown.
        let next = self.finish?.checked_sub(Self::TURN * (BURST - 1))?;
        (next > now).then_some(next)
    }
}

pub(super) enum Queue {
    Ready,
    Retry(Instant, Problem),
    Paused(Problem),
}

impl Queue {
    fn paused(why: Problem) -> Self {
        match why {
            Problem::StorageBusy | Problem::StorageUnavailable | Problem::KeysUnavailable => {
                Self::Retry(Instant::now() + Duration::from_secs(2), why)
            }
            _ => Self::Paused(why),
        }
    }

    fn problem(&self) -> Option<Problem> {
        match self {
            Self::Ready => None,
            Self::Retry(_, why) | Self::Paused(why) => Some(*why),
        }
    }
}

/// A missing receipt may mean one side cannot save. Back off just this
/// text so another connection can still carry replies and file transfers.
pub(super) struct Retry {
    key: MessageKey,
    losses: u8,
    pub(super) after: Instant,
}

impl Retry {
    fn missed(previous: Option<Self>, key: MessageKey, now: Instant) -> Self {
        let losses = previous
            .filter(|r| r.key == key)
            .map_or(1, |r| r.losses.saturating_add(1));
        let delay = match losses {
            1 => Duration::ZERO,
            n => Duration::from_secs(5 << (n - 2).min(4)),
        };
        Self {
            key,
            losses,
            after: now + delay,
        }
    }
}

pub(super) fn body(entry: Entry, talk: &Talk) -> Body {
    let text = match entry.content {
        Content::Text(text) => text,
        Content::File(file) => {
            let state = match file.status {
                FileStatus::Retained { width, height } => FileState::Retained { width, height },
                FileStatus::Stopped => FileState::Stopped(None),
                FileStatus::Complete => FileState::Saved(None),
                FileStatus::Unconfirmed => FileState::Unconfirmed(None),
            };
            return Body::File {
                mine: matches!(entry.key, Key::Outgoing(_)),
                name: file.name,
                size: file.size,
                state,
            };
        }
    };
    match entry.key {
        Key::Incoming(_) => Body::Theirs(text),
        Key::Outgoing(key) => {
            let delivery = match entry.confirmation {
                Some(saved) if saved == key => Delivery::Delivered,
                Some(_) => Delivery::Mismatched,
                None if talk.sending == Some(key) => Delivery::Sending,
                None if talk.queued.contains(&key) => Delivery::Queued,
                None => Delivery::Unconfirmed,
            };
            Body::Mine(text, delivery)
        }
    }
}

fn row(store: &Store, id: RowId, entry: Entry, talk: &Talk) -> Row {
    let quote = entry.answers.map(|key| social::quote(store, key));
    let reactions = match entry.content {
        Content::Text(_) => social::reactions(store, entry.key.peer(), id),
        Content::File(_) => Reactions::default(),
    };
    Row {
        quote,
        reactions,
        ..Row::new(id, body(entry, talk))
    }
}

impl Worker<'_> {
    pub(super) fn page(&mut self, chat: ChatId, older: bool) {
        let t = &mut self.talks[chat.0 as usize];
        let peer = self.profile.friend(chat).peer;
        let before = if older { t.older.as_ref() } else { None };
        if older && before.is_none() {
            self.out.emit(Tell::Page {
                chat,
                rows: Vec::new(),
                older,
                more: false,
            });
            return;
        }
        match self.profile.history.ordered_page(peer, before) {
            Ok(page) => {
                // The window retains older pages when switching conversations.
                if !t.paged || older {
                    t.older = page.older;
                    t.paged = true;
                }
                let rows = page
                    .rows
                    .into_iter()
                    .map(|(pos, entry)| {
                        if entry.is_ok()
                            && let Some(live) = t.files.live_row(RowId(pos))
                        {
                            return live;
                        }
                        let id = RowId(pos);
                        match entry {
                            Ok(entry) => row(&self.profile.history, id, entry, t),
                            Err(_) => Row::new(id, Body::Unreadable),
                        }
                    })
                    .collect();
                self.out.emit(Tell::Page {
                    chat,
                    rows,
                    older,
                    more: t.older.is_some(),
                });
                self.show_read(chat);
            }
            Err(e) => self.out.emit(Tell::NoHistory {
                chat,
                why: problem(e),
            }),
        }
    }

    fn show(&mut self, chat: ChatId, pos: u64, entry: Entry, unread: bool) {
        let id = RowId(pos);
        let t = &mut self.talks[chat.0 as usize];
        let newer = t.last.is_none_or(|last| last < id);
        if newer {
            t.last = Some(id);
        }
        if unread && t.unread.len() < 10_000 {
            t.unread.push_back(id);
        }
        let row = row(&self.profile.history, id, entry, t);
        self.out.emit(Tell::Row { chat, row });
        if unread || newer {
            self.chats();
        }
    }

    /// Display the stored entry and return its byte length if it is text.
    pub(super) fn refresh(&mut self, chat: ChatId, key: Key, unread: bool) -> Option<usize> {
        let why = match self.profile.history.locate(key) {
            Ok(Some((pos, entry))) => {
                let size = entry.text().map(str::len);
                self.show(chat, pos, entry, unread);
                return size;
            }
            Ok(None) => Problem::DamagedRecord,
            Err(e) => problem(e),
        };
        self.out.emit(Tell::NoHistory { chat, why });
        None
    }

    fn queued_message(&mut self, i: usize, ticket: Ticket) {
        let t = &mut self.talks[i];
        // Ticket zero belongs to the Hub. Its writes must not acknowledge
        // or invalidate a concurrent edit in the user's composer.
        if ticket != Ticket(0) {
            t.saved = Some(ticket);
        }
        // A new send can shorten a background retry without reordering an
        // active lookup or resetting the separate receipt deadline.
        if self.online && t.route_backoff {
            if let Some(job) = &t.routed {
                job.message();
            }
            t.retry_now();
        }
    }

    pub(super) fn send(
        &mut self,
        chat: ChatId,
        ticket: Ticket,
        text: String,
        answers: Option<RowId>,
    ) {
        self.talks[chat.0 as usize].exchange.sent();
        self.submit_text(chat, ticket, text, answers, || true);
    }

    /// Only a committed local enqueue returns true. The recipient's receipt
    /// is handled separately, even if a session is already connected.
    pub(super) fn submit_text(
        &mut self,
        chat: ChatId,
        ticket: Ticket,
        text: String,
        answers: Option<RowId>,
        allowed: impl FnOnce() -> bool,
    ) -> bool {
        let i = chat.0 as usize;
        let refuse = |why| {
            if ticket != Ticket(0) {
                self.out.emit(Tell::Refused { chat, ticket, why });
            }
        };
        if self.talks[i].checking.is_some() {
            refuse(Problem::StorageBusy);
            return false;
        }
        if let Some(why) = self.talks[i].queue.problem() {
            refuse(why);
            return false;
        }
        if ticket != Ticket(0) {
            self.talks[i].saved = None;
        }
        let friend = self.profile.friend(chat);
        // A new pairing cannot authorize messages queued for the previous one.
        let stranded = self.talks[i].session.is_none() && self.talks[i].route.needs_pairing();
        if friend.bond != Some(Bond::Friend) || stranded {
            refuse(Problem::NotConnected);
            return false;
        }
        let answers = match answers {
            None => None,
            Some(row) => match self.profile.history.text_key(friend.peer, row.0) {
                Ok(Some(key)) => Some(key),
                Ok(None) => {
                    refuse(Problem::DamagedRecord);
                    return false;
                }
                Err(e) => {
                    refuse(problem(e));
                    return false;
                }
            },
        };
        let Ok(random) = super::vault::random() else {
            refuse(Problem::KeysUnavailable);
            return false;
        };
        let key = MessageKey {
            recipient: friend.peer,
            message: u128::from_be_bytes(random),
        };
        let route = friend.route.clone();
        let result = if ticket == Ticket(0) {
            self.profile
                .history
                .enqueue_if_authorized(key, &text, &route, allowed)
        } else if let Some(answers) = answers {
            self.profile
                .history
                .enqueue_reply(key, &text, answers, &route)
        } else {
            self.profile.history.enqueue(key, &text, &route)
        };
        match result {
            Ok(true) => {
                self.queued_message(i, ticket);
                if ticket != Ticket(0) {
                    self.out.emit(Tell::Saved { chat, ticket });
                }
                self.reload_queue(i);
                if !self.dispatch(i) || self.talks[i].sending != Some(key) {
                    self.refresh(chat, Key::Outgoing(key), false);
                }
                return true;
            }
            Ok(false) => refuse(Problem::DamagedRecord),
            Err(Error::OutboxFull) => refuse(Problem::OutboxFull),
            Err(Error::InvalidText) => refuse(if text.trim().is_empty() {
                Problem::Empty
            } else {
                Problem::TooLong
            }),
            Err(e) => {
                if ticket != Ticket(0) {
                    self.out.emit(Tell::Checking { chat, ticket });
                }
                self.talks[i].checking =
                    Some(Check::new(Key::Outgoing(key), ticket, text, problem(e)));
                self.recheck(chat);
            }
        }
        false
    }

    pub(super) fn reload_queue(&mut self, i: usize) {
        let chat = ChatId(i as u64);
        let friend = self.profile.friend(chat);
        let talk = &mut self.talks[i];
        if friend.bond != Some(Bond::Friend) {
            talk.queued.clear();
            talk.retry_text = None;
            self.queue_state(i, Queue::Ready);
            return;
        }
        match self.profile.history.pending(friend.peer, &friend.route) {
            Ok(keys) => {
                let check = talk.queued.front() != keys.first() || talk.queue.problem().is_some();
                talk.queued = keys.into();
                if let Some(&key) = talk.queued.front() {
                    if check {
                        let route = friend.route.clone();
                        match self.profile.history.queued_text(key, &route) {
                            Ok(Some(_)) => {}
                            Ok(None) => return self.pause_queue(i, Problem::DamagedRecord),
                            Err(e) => return self.pause_queue(i, problem(e)),
                        }
                    }
                } else {
                    talk.retry_text = None;
                }
                self.queue_state(i, Queue::Ready);
            }
            Err(e) => self.pause_queue(i, problem(e)),
        }
    }

    fn queue_state(&mut self, i: usize, state: Queue) {
        let talk = &mut self.talks[i];
        if talk.queue.problem() != state.problem() {
            self.out.emit(Tell::OutboxPaused {
                chat: ChatId(i as u64),
                why: state.problem(),
            });
        }
        talk.queue = state;
    }

    fn pause_queue(&mut self, i: usize, why: Problem) {
        self.queue_state(i, Queue::paused(why));
    }

    pub(super) fn dispatch(&mut self, i: usize) -> bool {
        let chat = ChatId(i as u64);
        let t = &self.talks[i];
        if !self.online
            || t.session.is_none()
            || t.sending.is_some()
            || t.outgoing_text.resume(Instant::now()).is_some()
            || t.checking.is_some()
            || !matches!(t.queue, Queue::Ready)
        {
            return false;
        }
        let Some(&key) = self.talks[i].queued.front() else {
            return false;
        };
        if self.talks[i]
            .retry_text
            .as_ref()
            .is_some_and(|r| r.key == key && r.after > Instant::now())
        {
            return false;
        }
        let friend = self.profile.friend(chat);
        if friend.bond != Some(Bond::Friend) || friend.peer != key.recipient {
            return false;
        }
        let route = friend.route.clone();
        let item = match self.profile.history.queued_text(key, &route) {
            Ok(Some(item)) => item,
            Ok(None) => {
                self.reload_queue(i);
                self.refresh(chat, Key::Outgoing(key), false);
                return false;
            }
            Err(e) => {
                self.pause_queue(i, problem(e));
                return false;
            }
        };
        let t = &mut self.talks[i];
        let now = Instant::now();
        t.outgoing_text.charge(now, item.text().len());
        let until = now + t.files.text_timeout();
        t.sending = Some(key);
        if t.session
            .as_mut()
            .unwrap()
            .send_queued(item, until)
            .is_err()
        {
            self.disconnect(i);
        } else {
            self.refresh(chat, Key::Outgoing(key), false);
        }
        true
    }

    pub(super) fn retire_queue(&mut self, chat: ChatId, durable: bool) {
        // The profile can change in memory even if its directory sync fails.
        // Leave the previous pairing's on-disk permissions intact in that case.
        let peer = self.profile.friend(chat).peer;
        if durable && let Err(e) = self.profile.history.discard_outbox(peer) {
            self.out.emit(Tell::NoHistory {
                chat,
                why: problem(e),
            });
        }
        self.queue_state(chat.0 as usize, Queue::Ready);
        let t = &mut self.talks[chat.0 as usize];
        t.retry_text = None;
        for key in std::mem::take(&mut t.queued) {
            self.refresh(chat, Key::Outgoing(key), false);
        }
    }

    pub(super) fn retry_check(&mut self, chat: ChatId) {
        if self.talks[chat.0 as usize]
            .checking
            .as_ref()
            .is_some_and(|c| Instant::now() >= c.next)
        {
            self.recheck(chat);
        }
    }
    fn received_row(&mut self, chat: ChatId, key: Key, is_new: bool) {
        let talk = &mut self.talks[chat.0 as usize];
        if talk.resolves_failure(key, is_new) {
            talk.failed_receive = None;
            self.out.emit(Tell::NotReceived { chat, why: None });
        } else if let Some(failure) = &mut talk.failed_receive
            && failure.check == Some(key)
        {
            // The latest message is now visible. Do not count it as unread again.
            failure.check = None;
        }
    }

    pub(super) fn recheck(&mut self, chat: ChatId) {
        let i = chat.0 as usize;
        if let Some(key) = self.talks[i].failed_receive.as_ref().and_then(|f| f.check) {
            match self.profile.history.locate(key) {
                // Opening a chat alone must not dismiss a lost message.
                Ok(None) => {}
                Ok(Some((pos, entry))) => {
                    self.show(chat, pos, entry, true);
                    self.received_row(chat, key, false);
                }
                Err(e) => self.out.emit(Tell::NotReceived {
                    chat,
                    why: Some(problem(e)),
                }),
            }
        }
        self.recheck_send(chat);
    }

    pub(super) fn recheck_send(&mut self, chat: ChatId) {
        let i = chat.0 as usize;
        let Some(mut check) = self.talks[i].checking.take() else {
            return;
        };
        let ticket = check.ticket;
        let why = match self.profile.history.locate(check.key) {
            Ok(Some((pos, entry))) if entry.text() == Some(check.text.as_str()) => {
                self.reload_queue(i);
                self.show(chat, pos, entry, false);
                self.queued_message(i, ticket);
                if ticket != Ticket(0) {
                    self.out.emit(Tell::Saved { chat, ticket });
                }
                self.settle_draft(chat, check.draft, true);
                return;
            }
            Ok(None) => {
                if ticket != Ticket(0) {
                    self.out.emit(Tell::Refused {
                        chat,
                        ticket,
                        why: check.why,
                    });
                }
                self.settle_draft(chat, check.draft, false);
                return;
            }
            Ok(Some(_)) => Problem::DamagedRecord,
            Err(e) => problem(e),
        };
        check.next = Instant::now() + Duration::from_secs(1);
        self.talks[i].checking = Some(check);
        self.out.emit(Tell::NoHistory { chat, why });
    }

    pub(super) fn receive(&mut self, i: usize) -> bool {
        let chat = ChatId(i as u64);
        if !self.check_call(i) {
            return true;
        }
        let now = Instant::now();
        // A file piece can span many polls. The session keeps the first
        // deadline, so later traffic cannot keep an incomplete frame alive.
        let limit = if self.talks[i].files.queued_bytes() {
            Instant::now() + Duration::from_secs(12)
        } else {
            deadline()
        };
        let Some(session) = self.talks[i].session.as_mut() else {
            return false;
        };
        let event = session.poll_event(limit, &mut self.profile.history);
        match event {
            Ok(None) => return false,
            Ok(Some(Event::Received { key, is_new }))
            | Err(ReceiveError::ReceiptLost { key, is_new, .. }) => {
                let key = Key::Incoming(key);
                // Charge duplicates too. If the read fails after a successful
                // insert, the size is unknown so reserve a full message.
                let bytes = self.refresh(chat, key, is_new);
                self.talks[i]
                    .incoming_text
                    .charge(now, bytes.unwrap_or(damson_core::MAX_TEXT_BYTES));
                if bytes.is_some() {
                    self.received_row(chat, key, is_new);
                }
                if event.is_err() {
                    self.disconnect(i);
                }
            }
            Ok(Some(Event::Delivered(key))) => {
                self.talks[i].sending = None;
                self.talks[i].retry_text = None;
                self.talks[i].queued.retain(|pending| *pending != key);
                // A reaction to this text may have waited for it.
                self.talks[i].exchange.reacting = true;
                self.refresh(chat, Key::Outgoing(key), false);
            }
            Ok(Some(Event::Status)) => self.chats(),
            // A new name, reaction or read mark can write to the disk like a text.
            Ok(Some(Event::Profile(event))) => {
                if event == ProfileEvent::Changed {
                    self.talks[i].incoming_text.charge(now, 0);
                }
                self.profile_event(i, event);
            }
            Ok(Some(Event::Social(event))) => {
                if !matches!(event, SocialEvent::Typing) {
                    self.talks[i].incoming_text.charge(now, 0);
                }
                self.social_event(i, event);
            }
            Ok(Some(Event::Call(e))) => self.audio(chat, e),
            Ok(Some(Event::File(event))) => self.file_event(chat, event),
            Ok(Some(Event::IgnoredReceipt)) => {}
            Err(ReceiveError::Closed(_)) => self.disconnect(i),
            Err(ReceiveError::Incoming(key, error)) => {
                self.talks[i]
                    .incoming_text
                    .charge(now, damson_core::MAX_TEXT_BYTES);
                let uncertain =
                    matches!(&error, MessageError::Storage(e) if !matches!(e,Error::DamagedRecord));
                let key = Key::Incoming(key);
                self.out.emit(Tell::NotReceived {
                    chat,
                    why: Some(reason(error)),
                });
                self.talks[i].missed(key, uncertain);
                if uncertain && let Ok(Some((pos, entry))) = self.profile.history.locate(key) {
                    self.show(chat, pos, entry, true);
                    self.received_row(chat, key, false);
                }
                self.disconnect(i);
            }
            Err(ReceiveError::Confirmation(_, e)) => {
                self.out.emit(Tell::NoHistory {
                    chat,
                    why: problem(e),
                });
                self.disconnect(i);
            }
        }
        true
    }

    pub(super) fn disconnect(&mut self, i: usize) {
        self.close_audio(ChatId(i as u64));
        let t = &mut self.talks[i];
        t.stop_reconnect();
        t.retry = Instant::now() + Duration::from_millis(250);
        t.reconnecting = self.online;
        let Some(mut session) = t.session.take() else {
            return;
        };
        t.exchange = Default::default();
        session.swap_ring_history(&mut t.rings);
        if !self.profile.friend(ChatId(i as u64)).can_connect() {
            session.interrupt();
        } else if !self.online {
            session.disconnect_pending();
        }
        if let Some(key) = t.sending.take()
            && self.online
        {
            t.retry_text = Some(Retry::missed(t.retry_text.take(), key, Instant::now()));
        }
        self.disconnect_files(i);
        if self.profile.friend(ChatId(i as u64)).bond == Some(Bond::Friend) {
            self.reload_queue(i);
        }
        for key in session.finish() {
            self.refresh(ChatId(i as u64), Key::Outgoing(key), false);
        }
        self.chats();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn text_pacing_counts_bytes_and_replenishes_without_banking_idle_time() {
        let start = Instant::now();
        let mut pace = TextPace::<8>::default();
        for _ in 0..8 {
            assert!(pace.resume(start).is_none());
            pace.charge(start, 40);
        }
        let turn = Duration::from_millis(10);
        assert!(pace.resume(start) == Some(start + turn));
        assert!(pace.resume(start + turn).is_none());

        let idle = start + Duration::from_secs(60);
        for _ in 0..4 {
            assert!(pace.resume(idle).is_none());
            pace.charge(idle, 65536);
        }
        assert!(pace.resume(idle) == Some(idle + turn));
        pace.charge(idle + turn, 65536);
        assert!(pace.resume(idle + turn) == Some(idle + 3 * turn));

        // Draining a closing session must not stall its replacement.
        for _ in 0..16 {
            pace.charge(idle + turn, 65536);
        }
        assert!(pace.resume(idle + turn) == Some(idle + 3 * turn));
    }

    #[test]
    fn only_temporary_failures_are_retried_without_user_action() {
        for problem in [
            Problem::StorageBusy,
            Problem::StorageUnavailable,
            Problem::KeysUnavailable,
        ] {
            let before = Instant::now();
            let Queue::Retry(when, reason) = Queue::paused(problem) else {
                panic!("missing retry")
            };
            assert_eq!(reason, problem);
            let delay = Duration::from_secs(2);
            assert!((before + delay..=Instant::now() + delay).contains(&when));
        }
        for problem in [
            Problem::DamagedRecord,
            Problem::IncompleteHistory,
            Problem::NewerHistory,
            Problem::OlderHistory,
        ] {
            assert!(matches!(Queue::paused(problem),Queue::Paused(reason) if reason==problem));
        }
    }
}
