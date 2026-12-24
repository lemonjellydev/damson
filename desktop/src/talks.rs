//! What the window knows: my profile, chats, loaded rows, drafts and requests. No toolkit in here, so
//! the rules about drafts and late answers can be tested on their own.

use crate::link::{
    Answered, Ask, Chat, ChatId, CodeProblem, Connection, Invitation, Problem, Profile, ProfileId,
    ProfileProblem, Request, RequestId, Row, RowId, Tell, Ticket, put,
};
use std::collections::HashMap;
use std::ops::Range;

/// What is wrong in a conversation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Trouble {
    Sending(Problem),
    /// A message of the friend couldn't be saved.
    Receiving(Problem),
    History(Problem),
}

/// Where comparing values with a friend stands.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Compared {
    #[default]
    Idle,
    /// What I entered doesn't have the length of a value.
    Incomplete,
    /// I entered my own value instead of the friend's.
    Own,
    Waiting,
    Different,
    /// The result couldn't be saved, so nothing is known about the value.
    NotSaved(Problem),
}

/// A text that core is saving right now.
struct Saving {
    ticket: Ticket,
    /// Where it stands in the draft, until any part of it is edited.
    place: Option<Range<usize>>,
    /// Core doesn't know yet whether it was saved.
    checking: bool,
}

#[derive(Default)]
pub struct Talk {
    pub rows: Vec<Row>,
    draft: String,
    /// There are older rows that aren't loaded.
    pub more: bool,
    pub loading: bool,
    saving: Option<Saving>,
    /// Why the last text wasn't sent.
    refused: Option<Problem>,
    not_received: Option<Problem>,
    /// Why messages can't be shown.
    no_history: Option<Problem>,
    /// My value, which the friend enters on their side. Empty until core sends it.
    pub value: String,
    pub compared: Compared,
    /// The newest row that was reported as seen.
    seen: Option<RowId>,
    open: bool,
}

impl Talk {
    pub fn checking(&self) -> bool {
        self.saving.as_ref().is_some_and(|s| s.checking)
    }

    pub fn saving(&self) -> bool {
        self.saving.is_some()
    }

    pub fn missed_message(&self) -> bool {
        self.not_received.is_some()
    }

    /// A refused text comes first, because it needs an answer.
    pub fn trouble(&self) -> Option<Trouble> {
        let refused = self.refused.map(Trouble::Sending);
        refused
            .or(self.not_received.map(Trouble::Receiving))
            .or(self.no_history.map(Trouble::History))
    }

    /// Whether there is text besides what core is saving right now.
    fn unsent(&self) -> bool {
        let saving = self.saving.as_ref().and_then(|s| s.place.clone());
        let (before, after) = match saving {
            Some(place) => (&self.draft[..place.start], &self.draft[place.end..]),
            None => (self.draft.as_str(), ""),
        };
        !before.trim().is_empty() || !after.trim().is_empty()
    }

    pub fn draft(&self) -> &str {
        &self.draft
    }

    /// Replaces the whole draft.
    pub fn write(&mut self, draft: String) {
        if self.draft != draft {
            self.draft = draft;
            if let Some(saving) = &mut self.saving {
                saving.place = None;
            }
        }
    }

    /// The draft was edited in the text field. `selected` is the selection before that, or just the
    /// cursor, and `cursor` is where the cursor is now. Without them "go" that was replaced by
    /// "good" looks like "go" with "od" typed after it.
    pub fn edit(&mut self, draft: String, selected: Range<usize>, cursor: usize) {
        if let Some(saving) = &mut self.saving {
            let place = saving.place.take();
            saving.place = place.and_then(|place| {
                let (gone, came) = replaced(&self.draft, &draft, selected, cursor)?;
                if gone.start >= place.end {
                    Some(place)
                } else if gone.end <= place.start {
                    let start = place.start - gone.len() + came;
                    Some(start..start + place.len())
                } else {
                    None
                }
            });
        }
        self.draft = draft;
    }

    /// Ends saving if `ticket` is the text that is being saved.
    fn settle(&mut self, ticket: Ticket) -> Option<Saving> {
        self.saving.take_if(|s| s.ticket == ticket)
    }
}

/// Which part of `old` an edit replaced, and how long the new part is. `None` if that isn't certain,
/// for example after some kinds of undo.
fn replaced(
    old: &str,
    new: &str,
    selected: Range<usize>,
    cursor: usize,
) -> Option<(Range<usize>, usize)> {
    let gone = if selected.is_empty() && new.len() < old.len() {
        // Deleted without a selection. The cursor is where the deleted part was.
        cursor..cursor + (old.len() - new.len())
    } else {
        selected
    };
    let (before, after) = (old.get(..gone.start)?, old.get(gone.end..)?);
    let came = new.len().checked_sub(before.len() + after.len())?;
    (new.starts_with(before) && new.ends_with(after)).then_some((gone, came))
}

/// The state of a request I sent with somebody's code.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Joining {
    #[default]
    Idle,
    Waiting,
    Failed(CodeProblem),
}

/// The profile that is open, or the choice of one.
pub struct Me {
    /// `None` until core has looked for them.
    pub profiles: Option<Vec<Profile>>,
    pub opened: Option<Profile>,
    /// Core is creating or opening one.
    pub busy: bool,
    pub problem: Option<ProfileProblem>,
    pub connection: Connection,
}

impl Default for Me {
    fn default() -> Self {
        Self {
            profiles: None,
            opened: None,
            busy: false,
            problem: None,
            connection: Connection::Offline,
        }
    }
}

impl Me {
    fn start(&mut self, ask: Ask) -> Option<Ask> {
        if self.busy || self.opened.is_some() || self.profiles.is_none() {
            return None;
        }
        (self.busy, self.problem) = (true, None);
        Some(ask)
    }

    pub fn create(&mut self, name: &str) -> Option<Ask> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        self.start(Ask::CreateProfile(name.into()))
    }

    pub fn open(&mut self, id: ProfileId) -> Option<Ask> {
        self.start(Ask::OpenProfile(id))
    }
}

/// How long a value for comparing is, in characters.
const VALUE: usize = 64;

/// A code or a value without the spaces that make it easier to read.
fn bare(text: &str) -> String {
    let letters = text.chars().filter(|c| !c.is_whitespace());
    letters.map(|c| c.to_ascii_lowercase()).collect()
}

#[derive(Default)]
pub struct Talks {
    pub me: Me,
    pub chats: Vec<Chat>,
    talks: HashMap<ChatId, Talk>,
    pub invitation: Option<Invitation>,
    /// Why there is no code.
    pub no_invitation: Option<Problem>,
    pub requests: Vec<Request>,
    /// Requests that I answered, until core says what became of it.
    answering: Vec<Request>,
    /// Whose request I accepted without knowing whether both sides saved it.
    pub uncertain: Option<String>,
    pub joining: Joining,
    tickets: u64,
}

/// What a message from core changed, so only that is drawn again.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Change {
    /// My profile or my connection.
    pub me: bool,
    pub chats: bool,
    pub talk: Option<ChatId>,
    /// Older rows came in above the others.
    pub older: bool,
    /// My text was saved, so the conversation goes to its end.
    pub sent: bool,
    pub invite: bool,
    pub joined: Option<ChatId>,
    /// Core has closed everything.
    pub stopped: bool,
}

impl Talks {
    pub fn chat(&self, id: ChatId) -> Option<&Chat> {
        self.chats.iter().find(|c| c.id == id)
    }

    pub fn talk(&mut self, id: ChatId) -> &mut Talk {
        self.talks.entry(id).or_default()
    }

    pub fn older(&mut self, id: ChatId) -> Option<Ask> {
        let talk = self.talk(id);
        if !talk.more || talk.loading {
            return None;
        }
        talk.loading = true;
        Some(Ask::Older(id))
    }

    /// One text at a time. The draft stays until core says it is saved.
    pub fn submit(&mut self, id: ChatId) -> Option<Ask> {
        self.tickets += 1;
        let ticket = Ticket(self.tickets);
        let talk = self.talk(id);
        if talk.saving.is_some() || talk.draft.trim().is_empty() {
            return None;
        }
        talk.refused = None;
        let text = talk.draft.clone();
        talk.saving = Some(Saving {
            ticket,
            place: Some(0..text.len()),
            checking: false,
        });
        let chat = id;
        Some(Ask::Send { chat, ticket, text })
    }

    /// The end of a conversation is on the screen in a focused window.
    pub fn seen(&mut self, id: ChatId) -> Option<Ask> {
        let talk = self.talk(id);
        let through = talk.rows.last()?.id;
        if talk.seen.replace(through) == Some(through) {
            return None;
        }
        Some(Ask::Seen { chat: id, through })
    }

    pub fn join(&mut self, code: &str) -> Option<Ask> {
        let code = bare(code);
        if code.is_empty() || self.joining == Joining::Waiting {
            return None;
        }
        self.joining = Joining::Waiting;
        Some(Ask::Join(code))
    }

    pub fn invite(&mut self) -> Ask {
        (self.no_invitation, self.uncertain) = (None, None);
        Ask::Invite
    }

    /// Core is acting on my answer to this request.
    pub fn answering(&self, id: RequestId) -> bool {
        self.answering.iter().any(|r| r.id == id)
    }

    pub fn answer(&mut self, id: RequestId, accept: bool) -> Option<Ask> {
        if self.answering(id) {
            return None;
        }
        let request = self.requests.iter().find(|r| r.id == id)?;
        self.answering.push(request.clone());
        self.uncertain = None;
        Some(Ask::Answer {
            request: id,
            accept,
        })
    }

    /// Compares what the friend read out to me.
    pub fn verify(&mut self, chat: ChatId, value: &str) -> Option<Ask> {
        let value = bare(value);
        let talk = self.talk(chat);
        if talk.compared == Compared::Waiting {
            return None;
        }
        talk.compared = if value.len() != VALUE || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            Compared::Incomplete
        } else if value == bare(&talk.value) {
            Compared::Own
        } else {
            Compared::Waiting
        };
        (talk.compared == Compared::Waiting).then_some(Ask::Verify { chat, value })
    }

    /// The names of the chats with text that I haven't sent.
    pub fn unsent(&self) -> Vec<&str> {
        let unsent = |c: &&Chat| self.talks.get(&c.id).is_some_and(Talk::unsent);
        let names = self.chats.iter().filter(unsent);
        names.map(|c| c.name.as_str()).collect()
    }

    /// Core has ended. What it was doing gets no answer anymore, so those drafts are unsent again.
    pub fn lose_core(&mut self) {
        (self.me.connection, self.me.busy) = (Connection::Offline, false);
        self.talks.values_mut().for_each(|talk| talk.saving = None);
    }

    pub fn hear(&mut self, tell: Tell) -> Change {
        let mut change = Change::default();
        match tell {
            Tell::Profiles(profiles) => {
                self.me.profiles = Some(profiles);
                change.me = true;
            }
            Tell::Opened(profile) => {
                (self.me.busy, self.me.problem) = (false, None);
                self.me.opened = Some(profile);
                change.me = true;
            }
            Tell::NotOpened(why) => {
                (self.me.busy, self.me.problem) = (false, Some(why));
                change.me = true;
            }
            Tell::Connection(connection) => {
                self.me.connection = connection;
                change.me = true;
            }
            Tell::Chats(chats) => {
                self.chats = chats;
                change.chats = true;
            }
            Tell::Page {
                chat,
                rows,
                older,
                more,
            } => {
                change.talk = Some(chat);
                let talk = self.talk(chat);
                talk.no_history = None;
                if older {
                    (talk.loading, talk.more) = (false, more);
                    change.older = true;
                } else if !talk.open {
                    (talk.open, talk.more) = (true, more);
                }
                // Some of them can be there already: a recovered row, or a conversation that was
                // opened again.
                rows.into_iter().for_each(|row| put(&mut talk.rows, row));
            }
            Tell::Row { chat, row } => {
                let talk = self.talk(chat);
                // An unopened conversation gets this row with its first page.
                if talk.open {
                    put(&mut talk.rows, row);
                    change.talk = Some(chat);
                }
            }
            Tell::Saved { chat, ticket } => {
                let talk = self.talk(chat);
                if let Some(saved) = talk.settle(ticket) {
                    // Whatever was typed since then stays exactly as it is.
                    if let Some(place) = saved.place {
                        talk.draft.replace_range(place, "");
                    }
                    change.talk = Some(chat);
                    change.sent = true;
                }
            }
            Tell::Refused { chat, ticket, why } => {
                let talk = self.talk(chat);
                if talk.settle(ticket).is_some() {
                    talk.refused = Some(why);
                    change.talk = Some(chat);
                }
            }
            Tell::Checking { chat, ticket } => {
                let saving = self.talk(chat).saving.as_mut();
                if let Some(saving) = saving.filter(|s| s.ticket == ticket) {
                    saving.checking = true;
                    change.talk = Some(chat);
                }
            }
            Tell::NoHistory { chat, why } => {
                change.talk = Some(chat);
                let talk = self.talk(chat);
                talk.loading = false;
                talk.no_history = Some(why);
            }
            Tell::NotReceived { chat, why } => {
                change.talk = Some(chat);
                self.talk(chat).not_received = why;
            }
            Tell::Invitation(invitation) => {
                self.no_invitation = None;
                self.invitation = invitation;
                change.invite = true;
            }
            Tell::NoInvitation(why) => {
                self.no_invitation = Some(why);
                change.invite = true;
            }
            Tell::Requests(requests) => {
                self.requests = requests;
                change.chats = true;
                change.invite = true;
            }
            Tell::Joined(result) => {
                self.joining = match result {
                    Ok(_) => Joining::Idle,
                    Err(why) => Joining::Failed(why),
                };
                change.joined = result.ok();
                change.invite = true;
            }
            Tell::Answered { request, how } => {
                let at = self.answering.iter().position(|r| r.id == request);
                let answered = at.map(|at| self.answering.remove(at));
                match how {
                    Answered::Accepted(chat) => change.joined = Some(chat),
                    Answered::Declined => {}
                    Answered::Uncertain => self.uncertain = answered.map(|r| r.name),
                }
                change.invite = true;
            }
            Tell::Comparison { chat, value } => {
                self.talk(chat).value = value;
                change.talk = Some(chat);
            }
            Tell::Verification { chat, result } => {
                self.talk(chat).compared = match result {
                    Ok(true) => Compared::Idle,
                    Ok(false) => Compared::Different,
                    Err(why) => Compared::NotSaved(why),
                };
                change.talk = Some(chat);
            }
            Tell::Stopped => change.stopped = true,
        }
        change
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::{Body, Delivery, Presence};

    const FRIEND: ChatId = ChatId(1);

    fn row(id: u64, state: Delivery) -> Row {
        Row {
            id: RowId(id),
            at: Some(0),
            body: Body::Mine(id.to_string(), state),
        }
    }

    fn opened(ids: std::ops::Range<u64>) -> Talks {
        let mut talks = Talks::default();
        talks.hear(Tell::Page {
            chat: FRIEND,
            rows: ids.map(|i| row(i, Delivery::Delivered)).collect(),
            older: false,
            more: true,
        });
        talks
    }

    fn ids(talks: &mut Talks) -> Vec<u64> {
        talks.talk(FRIEND).rows.iter().map(|r| r.id.0).collect()
    }

    fn submit(talks: &mut Talks, text: &str) -> Ticket {
        talks.talk(FRIEND).write(text.into());
        match talks.submit(FRIEND) {
            Some(Ask::Send { ticket, .. }) => ticket,
            _ => panic!("not sent"),
        }
    }

    /// Replaces the selected part of the draft like the text field does.
    fn put_in(talks: &mut Talks, selected: Range<usize>, text: &str) {
        let talk = talks.talk(FRIEND);
        let mut draft = talk.draft().to_owned();
        draft.replace_range(selected.clone(), text);
        let cursor = selected.start + text.len();
        talk.edit(draft, selected, cursor);
    }

    /// Backspace: `length` bytes before the cursor go.
    fn erase(talks: &mut Talks, cursor: usize, length: usize) {
        let talk = talks.talk(FRIEND);
        let (mut draft, start) = (talk.draft().to_owned(), cursor - length);
        draft.replace_range(start..cursor, "");
        talk.edit(draft, cursor..cursor, start);
    }

    /// What is left of the draft when `text` was submitted, edited and then saved.
    fn left_after(text: &str, edits: impl FnOnce(&mut Talks)) -> String {
        let (mut talks, chat) = (opened(0..1), FRIEND);
        let ticket = submit(&mut talks, text);
        edits(&mut talks);
        assert!(talks.hear(Tell::Saved { chat, ticket }).sent);
        let left = talks.talk(FRIEND).draft().to_owned();
        // The same answer again changes nothing.
        assert!(!talks.hear(Tell::Saved { chat, ticket }).sent);
        assert_eq!(talks.talk(FRIEND).draft(), left);
        left
    }

    #[test]
    fn a_saved_text_leaves_exactly_what_was_typed_around_it() {
        assert_eq!(left_after("go", |_| {}), "");
        assert_eq!(left_after("go", |t| put_in(t, 2..2, " more")), " more");
        assert_eq!(left_after("go", |t| put_in(t, 2..2, "\n    x")), "\n    x");
        assert_eq!(left_after("go", |t| put_in(t, 0..0, "é ")), "é ");
        let both = |t: &mut Talks| {
            put_in(t, 0..0, "a");
            put_in(t, 3..3, "bc");
            erase(t, 5, 1);
            put_in(t, 0..1, "");
        };
        assert_eq!(left_after("go", both), "b");
    }

    #[test]
    fn a_rewritten_text_is_never_cut() {
        // Everything selected and replaced at once, or cleared and typed again.
        assert_eq!(
            left_after("go", |t| put_in(t, 0..2, "good game")),
            "good game"
        );
        let again = |t: &mut Talks| {
            put_in(t, 0..2, "");
            for (i, letter) in "good game".char_indices() {
                put_in(t, i..i, letter.encode_utf8(&mut [0; 4]));
            }
        };
        assert_eq!(left_after("go", again), "good game");
        // Backspace into the text, and typing in the middle of it.
        let shorter = |t: &mut Talks| {
            erase(t, 2, 1);
            put_in(t, 1..1, "ood");
        };
        assert_eq!(left_after("go", shorter), "good");
        assert_eq!(left_after("go", |t| put_in(t, 1..1, "o")), "goo");
        // A selection that reaches from newer text into it.
        let across = |t: &mut Talks| {
            put_in(t, 2..2, " on");
            put_in(t, 1..3, "");
        };
        assert_eq!(left_after("go", across), "gon");
        let whole = |t: &mut Talks| t.talk(FRIEND).write("good".into());
        assert_eq!(left_after("go", whole), "good");
    }

    #[test]
    fn an_unclear_edit_keeps_the_whole_draft() {
        // An undo that doesn't fit the cursor, and places inside of a letter or outside of the text.
        let odd = |t: &mut Talks| t.talk(FRIEND).edit("x go".into(), 2..2, 0);
        assert_eq!(left_after("go", odd), "x go");
        let inside = |t: &mut Talks| t.talk(FRIEND).edit("é!".into(), 1..1, 1);
        assert_eq!(left_after("é", inside), "é!");
        let outside = |t: &mut Talks| t.talk(FRIEND).edit("go!".into(), 9..9, 9);
        assert_eq!(left_after("go", outside), "go!");
    }

    #[test]
    fn a_refused_text_stays_and_can_be_sent_again() {
        let mut talks = opened(0..1);
        let ticket = submit(&mut talks, "first");
        assert!(talks.submit(FRIEND).is_none(), "one at a time");
        talks.hear(Tell::Refused {
            chat: FRIEND,
            ticket,
            why: Problem::DiskFull,
        });
        assert_eq!(talks.talk(FRIEND).draft(), "first");
        let trouble = Some(Trouble::Sending(Problem::DiskFull));
        assert_eq!(talks.talk(FRIEND).trouble(), trouble);
        assert_ne!(submit(&mut talks, "first"), ticket);
        assert_eq!(talks.talk(FRIEND).trouble(), None);
    }

    #[test]
    fn a_page_ends_only_the_error_about_messages() {
        let (mut talks, chat) = (opened(5..8), FRIEND);
        let (unread, full) = (Problem::StorageBusy, Problem::DiskFull);
        let page = |older| Tell::Page {
            chat,
            rows: Vec::new(),
            older,
            more: true,
        };
        for older in [true, false] {
            talks.hear(Tell::NoHistory { chat, why: unread });
            assert_eq!(talks.talk(FRIEND).trouble(), Some(Trouble::History(unread)));
            talks.hear(page(older));
            assert_eq!(talks.talk(FRIEND).trouble(), None);
        }
        // Neither error hides or ends the other.
        let ticket = submit(&mut talks, "first");
        let why = full;
        talks.hear(Tell::Refused { chat, ticket, why });
        talks.hear(Tell::NoHistory { chat, why: unread });
        assert_eq!(talks.talk(FRIEND).trouble(), Some(Trouble::Sending(full)));
        talks.hear(page(true));
        assert_eq!(talks.talk(FRIEND).trouble(), Some(Trouble::Sending(full)));
        talks.hear(Tell::NoHistory { chat, why: unread });
        submit(&mut talks, "first");
        assert_eq!(talks.talk(FRIEND).trouble(), Some(Trouble::History(unread)));
    }

    #[test]
    fn blank_drafts_are_not_sent() {
        let mut talks = opened(0..1);
        talks.talk(FRIEND).write(" \n".into());
        assert!(talks.submit(FRIEND).is_none());
    }

    #[test]
    fn older_rows_go_above_and_are_asked_for_once() {
        let mut talks = opened(50..53);
        assert!(talks.older(FRIEND) == Some(Ask::Older(FRIEND)));
        assert!(talks.older(FRIEND).is_none());
        talks.hear(Tell::Page {
            chat: FRIEND,
            rows: vec![row(48, Delivery::Delivered), row(49, Delivery::Delivered)],
            older: true,
            more: false,
        });
        assert_eq!(ids(&mut talks), [48, 49, 50, 51, 52]);
        assert!(talks.older(FRIEND).is_none(), "that was the last page");
    }

    #[test]
    fn an_older_page_never_doubles_a_row_that_is_already_there() {
        let (mut talks, chat) = (opened(50..53), FRIEND);
        // A recovered row can be older than the page that is loaded.
        let row_48 = row(48, Delivery::Unconfirmed);
        talks.hear(Tell::Row { chat, row: row_48 });
        assert!(talks.older(FRIEND).is_some());
        talks.hear(Tell::Page {
            chat,
            rows: (47..50).map(|id| row(id, Delivery::Delivered)).collect(),
            older: true,
            more: true,
        });
        assert_eq!(ids(&mut talks), [47, 48, 49, 50, 51, 52]);
        let changed = &talks.talk(FRIEND).rows[1];
        assert!(changed.body == Body::Mine("48".into(), Delivery::Delivered));
    }

    #[test]
    fn opening_again_keeps_older_rows_and_adds_new_ones_once() {
        let mut talks = opened(5..8);
        talks.hear(Tell::Page {
            chat: FRIEND,
            rows: vec![row(7, Delivery::Unconfirmed), row(8, Delivery::Sending)],
            older: false,
            more: true,
        });
        assert_eq!(ids(&mut talks), [5, 6, 7, 8]);
        let changed = &talks.talk(FRIEND).rows[2];
        assert!(changed.body == Body::Mine("7".into(), Delivery::Unconfirmed));
    }

    #[test]
    fn a_row_for_an_unopened_conversation_waits_for_its_page() {
        let mut talks = Talks::default();
        let chat = FRIEND;
        let row = row(9, Delivery::Delivered);
        let change = talks.hear(Tell::Row { chat, row });
        assert_eq!(change, Change::default());
        assert!(ids(&mut talks).is_empty());
    }

    #[test]
    fn nothing_is_sent_twice_while_core_is_checking() {
        let (mut talks, chat) = (opened(0..1), FRIEND);
        let ticket = submit(&mut talks, "first");
        talks.hear(Tell::Checking { chat, ticket });
        assert!(talks.talk(FRIEND).checking());
        put_in(&mut talks, 5..5, " and more");
        assert!(talks.submit(FRIEND).is_none());
        talks.hear(Tell::Saved { chat, ticket });
        assert!(!talks.talk(FRIEND).checking());
        assert_eq!(talks.talk(FRIEND).draft(), " and more");
        assert!(talks.submit(FRIEND).is_some());
        assert!(!talks.talk(FRIEND).checking());
    }

    #[test]
    fn a_late_answer_to_another_text_changes_nothing() {
        let (mut talks, chat) = (opened(0..1), FRIEND);
        let old = submit(&mut talks, "first");
        talks.hear(Tell::Saved { chat, ticket: old });
        let ticket = submit(&mut talks, "second");
        let late = || {
            let (ticket, why) = (old, Problem::DiskFull);
            [
                Tell::Checking { chat, ticket },
                Tell::Refused { chat, ticket, why },
                Tell::Saved { chat, ticket },
            ]
        };
        for checking in [false, true] {
            if checking {
                talks.hear(Tell::Checking { chat, ticket });
            }
            for tell in late() {
                assert_eq!(talks.hear(tell), Change::default());
                let talk = talks.talk(FRIEND);
                assert_eq!((talk.saving(), talk.checking()), (true, checking));
                assert_eq!((talk.draft(), talk.trouble()), ("second", None));
            }
        }
    }

    #[test]
    fn a_message_is_seen_once() {
        let (mut talks, chat) = (opened(5..8), FRIEND);
        let through = RowId(7);
        assert!(talks.seen(FRIEND) == Some(Ask::Seen { chat, through }));
        assert!(talks.seen(FRIEND).is_none());
        let row = row(8, Delivery::Delivered);
        talks.hear(Tell::Row { chat, row });
        let through = RowId(8);
        assert!(talks.seen(FRIEND) == Some(Ask::Seen { chat, through }));
        assert!(talks.seen(ChatId(2)).is_none(), "nothing is there to see");
    }

    #[test]
    fn a_profile_opens_once_and_a_failure_leaves_the_choice() {
        let mut talks = Talks::default();
        let me = Profile {
            id: ProfileId(7),
            name: "Alpha".into(),
        };
        assert!(talks.me.open(me.id).is_none(), "nothing is known yet");
        talks.hear(Tell::Profiles(vec![me.clone()]));
        assert!(talks.me.create("  ").is_none());
        assert!(talks.me.create(" Alpha ") == Some(Ask::CreateProfile("Alpha".into())));
        assert!(talks.me.open(me.id).is_none(), "one at a time");
        // The list can change before the new profile is open.
        talks.hear(Tell::Profiles(vec![me.clone()]));
        assert!(talks.me.busy);
        talks.hear(Tell::NotOpened(ProfileProblem::InUse));
        assert_eq!(talks.me.problem, Some(ProfileProblem::InUse));
        assert!(talks.me.open(me.id) == Some(Ask::OpenProfile(me.id)));
        assert_eq!(talks.me.problem, None);
        talks.hear(Tell::Opened(me.clone()));
        assert_eq!(talks.me.opened, Some(me.clone()));
        assert!(talks.me.open(me.id).is_none(), "one for the whole run");
    }

    fn asking(id: u64, name: &str) -> Request {
        Request {
            id: RequestId(id),
            name: name.into(),
            at: 0,
        }
    }

    #[test]
    fn an_answer_opens_a_chat_only_when_both_sides_saved_it() {
        let mut talks = Talks::default();
        let (first, second) = (asking(1, "Bravo"), asking(2, "Charlie"));
        talks.hear(Tell::Requests(vec![first.clone(), second.clone()]));
        let accept = Ask::Answer {
            request: first.id,
            accept: true,
        };
        assert!(talks.answer(first.id, true) == Some(accept));
        assert!(talks.answer(first.id, false).is_none(), "one answer each");
        assert!(talks.answer(second.id, true).is_some());
        // The request can be gone before its result is known.
        talks.hear(Tell::Requests(vec![]));
        let answered = |request, how| Tell::Answered { request, how };
        let change = talks.hear(answered(first.id, Answered::Uncertain));
        assert_eq!(change.joined, None);
        assert_eq!(talks.uncertain.as_deref(), Some("Bravo"));
        let change = talks.hear(answered(second.id, Answered::Accepted(FRIEND)));
        assert_eq!(change.joined, Some(FRIEND));
        assert!(!talks.answering(second.id));
        assert!(talks.answer(RequestId(9), true).is_none(), "unknown");
        assert!(talks.invite() == Ask::Invite);
        assert_eq!(talks.uncertain, None);
    }

    #[test]
    fn a_code_is_sent_without_the_spaces_that_group_it() {
        let mut talks = Talks::default();
        assert!(talks.join(" \n").is_none());
        assert!(talks.join(" 0a1B 2c3d\n4e") == Some(Ask::Join("0a1b2c3d4e".into())));
        assert!(talks.join("5f").is_none(), "one at a time");
        talks.hear(Tell::Joined(Err(CodeProblem::Uncertain)));
        assert_eq!(talks.joining, Joining::Failed(CodeProblem::Uncertain));
    }

    #[test]
    fn only_a_complete_value_of_the_friend_is_compared() {
        let (mut talks, chat) = (opened(0..1), FRIEND);
        let (mine, theirs) = ("0a1b".repeat(16), "2C3D ".repeat(16));
        let value = mine.clone();
        talks.hear(Tell::Comparison { chat, value });
        for (entered, compared) in [
            ("2c3d", Compared::Incomplete),
            (&"wxyz".repeat(16), Compared::Incomplete),
            (&mine, Compared::Own),
        ] {
            assert!(talks.verify(chat, entered).is_none());
            assert_eq!(talks.talk(chat).compared, compared);
        }
        let value = "2c3d".repeat(16);
        assert!(talks.verify(chat, &theirs) == Some(Ask::Verify { chat, value }));
        assert!(talks.verify(chat, &theirs).is_none(), "one at a time");
        let answer = |result| Tell::Verification { chat, result };
        talks.hear(answer(Ok(false)));
        assert_eq!(talks.talk(chat).compared, Compared::Different);
        assert!(talks.verify(chat, &theirs).is_some());
        // A full disk must not look like a wrong value.
        let why = Problem::DiskFull;
        talks.hear(answer(Err(why)));
        assert_eq!(talks.talk(chat).compared, Compared::NotSaved(why));
        assert!(talks.verify(chat, &theirs).is_some());
        talks.hear(answer(Ok(true)));
        assert_eq!(talks.talk(chat).compared, Compared::Idle);
    }

    #[test]
    fn a_message_that_was_not_received_is_named_until_core_clears_it() {
        let (mut talks, chat) = (opened(0..1), FRIEND);
        let full = Some(Problem::DiskFull);
        talks.hear(Tell::NotReceived { chat, why: full });
        let trouble = Some(Trouble::Receiving(Problem::DiskFull));
        assert_eq!(talks.talk(FRIEND).trouble(), trouble);
        // A page doesn't mean that anything can be saved again.
        talks.hear(Tell::Page {
            chat,
            rows: Vec::new(),
            older: false,
            more: false,
        });
        assert_eq!(talks.talk(FRIEND).trouble(), trouble);
        talks.hear(Tell::NotReceived { chat, why: None });
        assert_eq!(talks.talk(FRIEND).trouble(), None);
    }

    fn friend() -> Chat {
        Chat {
            id: FRIEND,
            name: "Alpha".into(),
            presence: Presence::Online,
            playing: None,
            status: String::new(),
            verified: false,
            typing: false,
            unread: 0,
        }
    }

    #[test]
    fn unsent_text_is_known_before_the_program_ends() {
        let mut talks = opened(0..1);
        talks.hear(Tell::Chats(vec![friend()]));
        assert!(talks.unsent().is_empty());
        talks.talk(FRIEND).write(" \n".into());
        assert!(talks.unsent().is_empty());
        submit(&mut talks, "first");
        assert!(talks.unsent().is_empty(), "core is saving it");
        put_in(&mut talks, 5..5, " and more");
        assert_eq!(talks.unsent(), ["Alpha"]);
        put_in(&mut talks, 0..5, "last");
        assert_eq!(talks.unsent(), ["Alpha"]);
        let mut talks = opened(0..1);
        talks.hear(Tell::Chats(vec![friend()]));
        submit(&mut talks, "first");
        talks.lose_core();
        assert_eq!(talks.unsent(), ["Alpha"], "nobody saves it anymore");
    }
}
