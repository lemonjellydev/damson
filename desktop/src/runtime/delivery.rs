//! Derive every displayed delivery status from the current attempt and
//! authenticated storage. Reconciliation is a read, never another send.
use super::{Worker, deadline};
use crate::link::*;
use damson_core::{
    MessageError,
    history::{Content, Entry, FileStatus, Key},
    sqlite::Error,
};
use damson_transport::{Event, ReceiveError, SendError};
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

pub(super) fn body(entry: Entry, sending: bool) -> Body {
    let text = match entry.content {
        Content::Text(text) => text,
        Content::File(file) => {
            let state = match (entry.key, file.status) {
                (_, FileStatus::Stopped) => "File transfer stopped",
                (Key::Incoming(_), FileStatus::Complete) => "File saved",
                (Key::Incoming(_), FileStatus::Unconfirmed) => "File save unconfirmed",
                (Key::Outgoing(_), FileStatus::Complete) => "File delivered",
                (Key::Outgoing(_), FileStatus::Unconfirmed) => "File delivery unconfirmed",
            };
            let text = format!("{state} · {} bytes\n{}", file.size, file.name.as_str());
            return match entry.key {
                Key::Incoming(_) => Body::Theirs(text),
                Key::Outgoing(_) => Body::Mine(
                    text,
                    if file.status == FileStatus::Complete {
                        Delivery::Delivered
                    } else {
                        Delivery::Unconfirmed
                    },
                ),
            };
        }
    };
    match entry.key {
        Key::Incoming(_) => Body::Theirs(text),
        Key::Outgoing(key) => {
            let delivery = match entry.confirmation {
                Some(saved) if saved == key => Delivery::Delivered,
                Some(_) => Delivery::Mismatched,
                None if sending => Delivery::Sending,
                None => Delivery::Unconfirmed,
            };
            Body::Mine(text, delivery)
        }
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
                        let body = entry
                            .map(|e| {
                                let sending = t.sending.contains(&e.key);
                                body(e, sending)
                            })
                            .unwrap_or(Body::Unreadable);
                        Row {
                            id: RowId(pos),
                            at: None,
                            body,
                        }
                    })
                    .collect();
                self.out.emit(Tell::Page {
                    chat,
                    rows,
                    older,
                    more: t.older.is_some(),
                });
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
        let sending = t.sending.contains(&entry.key);
        let newer = t.last.is_none_or(|last| last < id);
        if newer {
            t.last = Some(id);
        }
        if unread && t.unread.len() < 10_000 {
            t.unread.push_back(id);
        }
        self.out.emit(Tell::Row {
            chat,
            row: Row {
                id,
                at: None,
                body: body(entry, sending),
            },
        });
        if unread || newer {
            self.chats();
        }
    }

    fn refresh(&mut self, chat: ChatId, key: Key, unread: bool) -> bool {
        let why = match self.profile.history.locate(key) {
            Ok(Some((pos, entry))) => {
                self.show(chat, pos, entry, unread);
                return true;
            }
            Ok(None) => Problem::DamagedRecord,
            Err(e) => problem(e),
        };
        self.out.emit(Tell::NoHistory { chat, why });
        false
    }

    pub(super) fn send(&mut self, chat: ChatId, ticket: Ticket, text: String) {
        let i = chat.0 as usize;
        let refuse = |why| self.out.emit(Tell::Refused { chat, ticket, why });
        if self.talks[i].checking.is_some() {
            refuse(Problem::StorageBusy);
            return;
        }
        self.talks[i].saved = None;
        let Some(session) = &mut self.talks[i].session else {
            refuse(Problem::NotConnected);
            return;
        };
        let until = Instant::now() + Duration::from_secs(5);
        let result = session.send(text.clone(), until, &mut self.profile.history);
        match result {
            Ok(key) => {
                let key = Key::Outgoing(key);
                self.talks[i].sending.insert(key);
                self.talks[i].saved = Some(ticket);
                self.out.emit(Tell::Saved { chat, ticket });
                self.refresh(chat, key, false);
            }
            Err(SendError::Unconfirmed(key, _)) => {
                self.talks[i].saved = Some(ticket);
                self.out.emit(Tell::Saved { chat, ticket });
                self.talks[i].sending.insert(Key::Outgoing(key));
                self.disconnect(i);
            }
            Err(SendError::Closed) => {
                refuse(Problem::NotConnected);
                self.disconnect(i);
            }
            Err(SendError::Busy) => refuse(Problem::StorageBusy),
            Err(SendError::Randomness) => refuse(Problem::KeysUnavailable),
            Err(SendError::Rejected(key, MessageError::Storage(e))) => {
                self.out.emit(Tell::Checking { chat, ticket });
                self.talks[i].checking =
                    Some(Check::new(Key::Outgoing(key), ticket, text, problem(e)));
                self.recheck(chat);
            }
            Err(SendError::Rejected(_, e)) => refuse(reason(e)),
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
                self.show(chat, pos, entry, false);
                self.talks[i].saved = Some(ticket);
                self.out.emit(Tell::Saved { chat, ticket });
                self.settle_draft(chat, check.draft, true);
                return;
            }
            Ok(None) => {
                self.out.emit(Tell::Refused {
                    chat,
                    ticket,
                    why: check.why,
                });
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
        let Some(session) = self.talks[i].session.as_mut() else {
            return false;
        };
        match session.readable_now() {
            Ok(false) => return false,
            Err(_) => {
                self.disconnect(i);
                return true;
            }
            Ok(true) => {}
        }
        match session.next_event(deadline(), &mut self.profile.history) {
            Ok(Event::Received { key, is_new }) => {
                let key = Key::Incoming(key);
                if self.refresh(chat, key, is_new) {
                    self.received_row(chat, key, is_new);
                }
            }
            Ok(Event::Delivered(key)) => {
                let key = Key::Outgoing(key);
                self.talks[i].sending.remove(&key);
                self.refresh(chat, key, false);
            }
            Ok(Event::File(damson_transport::FileEvent::Offered { file, .. })) => {
                if session.refuse_file(file, deadline()).is_err() {
                    self.disconnect(i);
                }
            }
            Ok(Event::File(
                damson_transport::FileEvent::Stopping | damson_transport::FileEvent::Stopped(_),
            )) => {}
            Ok(Event::File(_)) => self.disconnect(i),
            Ok(Event::IgnoredReceipt) => {}
            Err(ReceiveError::Closed(_)) => self.disconnect(i),
            Err(ReceiveError::ReceiptLost(key, _)) => {
                self.refresh(chat, Key::Incoming(key), true);
                self.disconnect(i);
            }
            Err(ReceiveError::Incoming(key, error)) => {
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
        let t = &mut self.talks[i];
        t.listener = None;
        t.dial = None;
        t.retry = Instant::now() + Duration::from_millis(250);
        t.reconnecting = self.online;
        let Some(session) = t.session.take() else {
            return;
        };
        t.sending.clear();
        for key in session.finish() {
            self.refresh(ChatId(i as u64), Key::Outgoing(key), false);
        }
        self.chats();
    }
}
