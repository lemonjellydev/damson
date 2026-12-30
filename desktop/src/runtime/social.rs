//! Replies, reactions, read marks and typing for one friend. The history keeps
//! what the friend still has to learn, so nothing depends on this session.
use super::{Worker, deadline, delivery::problem, profile::Store};
use crate::link::*;
use damson_core::{PeerId, history::Key, sqlite::Error};
use damson_transport::SocialEvent;
use std::io;
use std::time::{Duration, Instant};

/// The window repeats typing sooner than this while it goes on.
const TYPING: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_secs(2);
const MAX_QUOTE: usize = 200;

pub(super) struct Exchange {
    /// The friend's reaction that isn't saved yet.
    received: Option<(Key, Smileys)>,
    /// A reaction may be waiting in the history.
    pub(super) reacting: bool,
    /// The read mark has to be loaded for the current pairing.
    load: bool,
    read: Option<u128>,
    retry: Option<Instant>,
    typing: Option<Instant>,
    /// Typing by the friend, as the window shows it.
    shown: bool,
}

impl Default for Exchange {
    fn default() -> Self {
        Self {
            received: None,
            reacting: true,
            load: true,
            read: None,
            retry: None,
            typing: None,
            shown: false,
        }
    }
}

impl Exchange {
    /// The text is on its way, so the typing is over.
    pub(super) fn sent(&mut self) {
        self.typing = None;
    }
}

enum Stop {
    Storage,
    Closed(io::Error),
}

impl From<Error> for Stop {
    fn from(_: Error) -> Self {
        Self::Storage
    }
}

impl From<io::Error> for Stop {
    fn from(e: io::Error) -> Self {
        Self::Closed(e)
    }
}

pub(super) fn quote(store: &Store, answers: Key) -> Quote {
    let found = store.locate(answers).ok().flatten();
    let found = found.and_then(|(position, entry)| {
        let words: Vec<_> = entry.text()?.split_whitespace().collect();
        let text = words.join(" ").chars().take(MAX_QUOTE).collect();
        Some((RowId(position), text))
    });
    Quote {
        mine: matches!(answers, Key::Outgoing(_)),
        found,
    }
}

/// Damaged reactions are left out. The message itself stays readable.
pub(super) fn reactions(store: &Store, peer: PeerId, row: RowId) -> Reactions {
    store.reactions(peer, row.0).unwrap_or_default()
}

impl Worker<'_> {
    pub(super) fn typing(&mut self, chat: ChatId, on: bool) {
        let until = on.then(|| Instant::now() + TYPING);
        self.talks[chat.0 as usize].exchange.typing = until;
    }

    pub(super) fn react(&mut self, chat: ChatId, row: RowId, smiley: u32) {
        let i = chat.0 as usize;
        let friend = self.profile.friend(chat);
        let (peer, route) = (friend.peer, friend.route.clone());
        let stranded = self.talks[i].session.is_none() && self.talks[i].route.needs_pairing();
        let result = if friend.bond != Some(Bond::Friend) || stranded {
            Err(Problem::NotConnected)
        } else {
            let history = &mut self.profile.history;
            history
                .reactions(peer, row.0)
                .and_then(|now| history.react(peer, row.0, now.mine.toggled(smiley), &route))
                .and_then(|_| history.text_key(peer, row.0))
                .map_err(problem)
        };
        match result {
            Ok(Some(key)) => {
                self.talks[i].exchange.reacting = true;
                self.refresh(chat, key, false);
            }
            // Only texts offer this.
            Ok(None) => {}
            Err(why) => self.out.emit(Tell::NotReacted { chat, why }),
        }
    }

    /// Texts that were just read, newest first. While the user doesn't share
    /// this, nothing is noted, so turning it on later reveals nothing earlier.
    pub(super) fn note_read(&mut self, chat: ChatId, rows: &[RowId]) {
        let friend = self.profile.friend(chat);
        if !self.profile.shares().read || friend.bond != Some(Bond::Friend) {
            return;
        }
        let (peer, route) = (friend.peer, friend.route.clone());
        for row in rows {
            match self.profile.history.mark_read(peer, row.0, &route) {
                // A file has no mark. The text before it does.
                Ok(false) => {}
                Ok(true) => {
                    self.talks[chat.0 as usize].exchange.load = true;
                    return;
                }
                // The next text that is read covers this one.
                Err(_) => return,
            }
        }
    }

    pub(super) fn show_read(&self, chat: ChatId) {
        let peer = self.profile.friend(chat).peer;
        if let Ok(row) = self.profile.history.read_by_friend(peer) {
            let row = row.map(RowId);
            self.out.emit(Tell::ReadByFriend { chat, row });
        }
    }

    pub(super) fn social_event(&mut self, i: usize, event: SocialEvent) {
        let chat = ChatId(i as u64);
        let friend = self.profile.friend(chat);
        if friend.bond != Some(Bond::Friend) {
            return;
        }
        let route = friend.route.clone();
        let exchange = &mut self.talks[i].exchange;
        match event {
            SocialEvent::Reaction(key, smileys) => {
                exchange.received = Some((key, smileys));
                exchange.retry = None;
            }
            SocialEvent::Confirmed(key, smileys) => {
                exchange.reacting = true;
                // If this fails, the friend receives the same reaction again.
                let history = &mut self.profile.history;
                if history.confirm_reaction(key, smileys, &route).is_err() {
                    exchange.retry = Some(Instant::now() + RETRY);
                }
            }
            SocialEvent::Read(key) => {
                // The friend repeats it in the next session.
                if let Ok(Some(_)) = self.profile.history.save_read(key, &route) {
                    self.show_read(chat);
                }
            }
            SocialEvent::Typing => {}
        }
    }

    /// Exchange what is due with a connected friend. Never waits for storage.
    pub(super) fn exchange(&mut self, i: usize) -> io::Result<()> {
        if self.profile.friend(ChatId(i as u64)).bond != Some(Bond::Friend) {
            return Ok(());
        }
        let shares = self.profile.shares();
        let t = &mut self.talks[i];
        let Some(session) = t.session.as_mut().filter(|s| s.supports_social()) else {
            return Ok(());
        };
        let now = Instant::now();
        let typing = t.exchange.typing.is_some_and(|until| now < until);
        session.sync_typing(shares.typing && typing, deadline())?;
        let shown = session.peer_typing();
        if std::mem::replace(&mut t.exchange.shown, shown) != shown {
            self.chats();
        }
        if self.talks[i].exchange.retry.is_some_and(|at| now < at) {
            return Ok(());
        }
        match self.exchange_stored(i, shares.read) {
            Ok(()) => self.talks[i].exchange.retry = None,
            Err(Stop::Storage) => self.talks[i].exchange.retry = Some(now + RETRY),
            Err(Stop::Closed(e)) => return Err(e),
        }
        Ok(())
    }

    fn exchange_stored(&mut self, i: usize, share_read: bool) -> Result<(), Stop> {
        let chat = ChatId(i as u64);
        if let Some((key, smileys)) = self.talks[i].exchange.received {
            let changed = self.profile.history.save_reaction(key, smileys)?;
            let t = &mut self.talks[i];
            t.exchange.received = None;
            if let Some(session) = &mut t.session {
                session.confirm_reaction(deadline())?;
            }
            if changed.is_some() {
                self.refresh(chat, key, false);
            }
        }
        let friend = self.profile.friend(chat);
        let history = &self.profile.history;
        let t = &mut self.talks[i];
        let Some(session) = &mut t.session else {
            return Ok(());
        };
        if t.exchange.load {
            t.exchange.read = history.read_mark(friend.peer, &friend.route)?;
            t.exchange.load = false;
        }
        if let Some(message) = t.exchange.read.filter(|_| share_read) {
            session.sync_read(message, deadline())?;
        }
        if t.exchange.reacting && !session.awaits_reaction() {
            let next = history.pending_reaction(friend.peer, &friend.route)?;
            if let Some((key, smileys)) = next {
                session.send_reaction(key, smileys, deadline())?;
            }
            t.exchange.reacting = false;
        }
        Ok(())
    }
}
