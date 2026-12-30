//! Maintains the desktop's in-memory conversation state independently of Slint.
//! Commands carry tickets so delayed worker responses can be matched to the
//! original draft, search or request after the user switches conversations.

use crate::agents::Agents;
use crate::calls::Calls;
use crate::clips::Clips;
use crate::keys::Keys;
use crate::link::{
    Answered, Appearance, Ask, Bond, CallId, Chat, ChatId, CodeProblem, Connection, FileAnswer,
    FileName, FileProblem, Invitation, ManageProblem, Management, MediaSettings, OfferId, Presence,
    Problem, Profile, ProfileId, ProfileProblem, RelayStatus, Request, RequestId, RequestMatch,
    Resume, Row, RowId, Sending, StatusProblem, Tell, Ticket, Unfinished, put, same_name,
};
use crate::media::Previews;
use crate::screens::Screen;
use damson_core::frame::valid_status;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Conversation errors that can remain visible across worker updates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Trouble {
    Sending(Problem),
    Outbox(Problem),
    /// The worker failed to persist an incoming message.
    Receiving(Problem),
    /// The latest draft exists only in the editor.
    Keeping(Problem),
    History(Problem),
    /// The stored draft could not be read.
    Lost(Problem),
}

/// Outcome of comparing a contact's verification value.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Compared {
    #[default]
    Idle,
    /// The normalized input has the wrong length or contains a non-hexadecimal character.
    Incomplete,
    /// The user entered the local verification value instead of the peer's.
    Own,
    Waiting,
    Different,
    /// Persistence failed. The comparison result is unknown.
    NotSaved(Problem),
}

/// Tracks a submitted draft until the worker resolves the local write.
struct Saving {
    ticket: Ticket,
    /// Byte range to remove on success. Editing that range invalidates it.
    place: Option<Range<usize>>,
    /// The worker is reconciling an uncertain write.
    checking: bool,
}

/// Tracks the draft expected on disk after pending commands complete.
/// A concurrent send can commit or fail before the draft write runs.
#[derive(Default)]
struct Kept {
    /// Last draft loaded or submitted for storage. It may lag behind the editor.
    text: String,
    /// Remaining draft if the submitted text was committed as a message.
    rest: String,
    /// Outstanding draft write.
    asked: Option<Ticket>,
    /// Another save was requested while a draft write was outstanding.
    due: bool,
    /// A failed write may leave an older draft on disk.
    failed: Option<Problem>,
    /// Loading the previously saved draft failed.
    lost: Option<Problem>,
}

/// A local attachment staged for the next explicit send in this chat.
pub struct Parcel {
    path: PathBuf,
    /// Keep a displayable name for invalid paths without treating it as a valid transfer name.
    pub name: Result<FileName, String>,
    /// Pending until the asynchronous metadata check completes.
    pub size: Option<u64>,
    /// Identifies the pending file submission.
    ticket: Option<Ticket>,
    pub problem: Option<FileProblem>,
}

impl Parcel {
    fn new(path: PathBuf) -> Self {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let exact = path.file_name().and_then(|name| name.to_str());
        let valid = exact.and_then(|name| FileName::new(name).ok());
        let name = valid.ok_or_else(|| name.into_owned());
        Self {
            problem: name.is_err().then_some(FileProblem::InvalidName),
            path,
            name,
            size: None,
            ticket: None,
        }
    }

    pub fn sending(&self) -> bool {
        self.ticket.is_some()
    }

    /// A busy transfer rejects the submission but allows a retry with the same file.
    pub fn wrong(&self) -> bool {
        self.problem.is_some_and(|why| why != FileProblem::Busy)
    }

    /// Allow retries for transient errors. Invalid files require a new selection.
    pub fn ready(&self) -> bool {
        use FileProblem::{Elsewhere, InvalidName, NotAFile, Read, TooLarge};
        self.size.is_some()
            && !self.sending()
            && !matches!(
                self.problem,
                Some(Elsewhere | InvalidName | NotAFile | Read | TooLarge)
            )
    }
}

/// Incoming file metadata awaiting consent. The transfer requires an explicit save action.
pub struct Offer {
    pub id: OfferId,
    pub name: FileName,
    pub size: u64,
    /// Prevent duplicate responses while the worker handles the first one.
    pub answered: bool,
    pub problem: Option<FileProblem>,
    seen: bool,
}

#[derive(Default)]
pub struct Talk {
    pub rows: Vec<Row>,
    draft: String,
    kept: Kept,
    /// Earlier history is available for pagination.
    pub more: bool,
    pub loading: bool,
    saving: Option<Saving>,
    /// Failure of the most recent text submission.
    refused: Option<Problem>,
    not_received: Option<Problem>,
    pub paused: Option<Problem>,
    /// Error loading the conversation history.
    no_history: Option<Problem>,
    /// Local verification value for this friendship. Empty until supplied by the worker.
    pub value: String,
    pub compared: Compared,
    /// At most one contact change may be pending per chat.
    managing: Option<(Ticket, Management)>,
    /// Retain the failed action so the UI can report it in context.
    pub unmanaged: Option<(Management, ManageProblem)>,
    pub parcel: Option<Parcel>,
    pub offer: Option<Offer>,
    /// Highest row reported as seen.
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

    pub fn managing(&self) -> bool {
        self.managing.is_some()
    }

    /// Stop accepting sends as soon as removal or blocking is requested.
    pub fn parting(&self) -> bool {
        let change = self.managing.as_ref().map(|(_, change)| change);
        matches!(change, Some(Management::Remove | Management::Block))
    }

    /// Discard connection-specific state when the friendship ends. Retain the local history.
    fn part(&mut self) {
        (self.refused, self.not_received) = (None, None);
        self.paused = None;
        (self.parcel, self.offer) = (None, None);
        self.compared = Compared::Idle;
        self.value.clear();
    }

    /// Prioritize a rejected send so the user can resolve the pending text.
    pub fn trouble(&self) -> Option<Trouble> {
        let refused = self.refused.map(Trouble::Sending);
        refused
            .or(self.not_received.map(Trouble::Receiving))
            .or(self.paused.map(Trouble::Outbox))
            .or(self.stored_trouble())
    }

    /// Storage errors that remain relevant while disconnected.
    pub fn stored_trouble(&self) -> Option<Trouble> {
        let keeping = self.kept.failed.map(Trouble::Keeping);
        keeping
            .or(self.no_history.map(Trouble::History))
            .or(self.kept.lost.map(Trouble::Lost))
    }

    /// Remove only the still-unmodified span of the pending message from a copy of the draft.
    fn rest(&self) -> String {
        let mut rest = self.draft.clone();
        if let Some(place) = self.saving.as_ref().and_then(|s| s.place.clone()) {
            rest.replace_range(place, "");
        }
        rest
    }

    /// Check whether the latest draft covers both send outcomes. Its write may still be pending.
    fn is_kept(&self) -> bool {
        self.kept.failed.is_none()
            && self.kept.text == worth(&self.draft)
            && (self.saving.is_none() || self.kept.rest == worth(&self.rest()))
    }

    /// Warn on quit if a nonempty draft could be lost. A pending send is covered
    /// when the saved draft accounts for either outcome.
    fn unsaved(&self) -> bool {
        let kept = self.is_kept() && self.kept.asked.is_none();
        !kept && !worth(&self.draft).is_empty()
    }

    pub fn draft(&self) -> &str {
        &self.draft
    }

    pub fn write(&mut self, draft: String) {
        if self.draft != draft {
            self.draft = draft;
            if let Some(saving) = &mut self.saving {
                saving.place = None;
            }
        }
    }

    /// The pre-edit selection and post-edit cursor are UTF-8 byte offsets.
    /// Replacing "go" with "good" and appending "od" produce identical text,
    /// but only the append preserves the original submitted span.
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

    /// A late completion must not clear a newer submission.
    fn settle(&mut self, ticket: Ticket) -> Option<Saving> {
        self.saving.take_if(|s| s.ticket == ticket)
    }
}

/// Normalize whitespace-only drafts to the empty draft used for deletion.
fn worth(draft: &str) -> &str {
    if draft.trim().is_empty() { "" } else { draft }
}

/// Return the replaced byte range and the inserted byte count. If the
/// cursor cannot explain the edit, preserve the entire draft.
fn replaced(
    old: &str,
    new: &str,
    selected: Range<usize>,
    cursor: usize,
) -> Option<(Range<usize>, usize)> {
    let gone = if selected.is_empty() && new.len() < old.len() {
        // With no selection, a deletion leaves the caret at the start of the removed range.
        cursor..cursor + (old.len() - new.len())
    } else {
        selected
    };
    let (before, after) = (old.get(..gone.start)?, old.get(gone.end..)?);
    let came = new.len().checked_sub(before.len() + after.len())?;
    (new.starts_with(before) && new.ends_with(after)).then_some((gone, came))
}

/// State of an outgoing invitation request.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Joining {
    #[default]
    Idle,
    /// Locating the inviter.
    Looking(Ticket),
    /// The inviter received the request. Approval is still pending.
    Asked(Ticket),
    /// Cancellation may race with approval. Wait for the worker's final result.
    Stopping(Ticket),
    Failed(CodeProblem),
}

impl Joining {
    /// Identify the active request so a late reply cannot resolve a later attempt.
    pub fn ticket(self) -> Option<Ticket> {
        match self {
            Self::Looking(ticket) | Self::Asked(ticket) | Self::Stopping(ticket) => Some(ticket),
            Self::Idle | Self::Failed(_) => None,
        }
    }
}

/// Action number that authorizes one retry. A running attempt has none.
fn number(state: Resume) -> Option<u64> {
    match state {
        Resume::Ready(number)
        | Resume::Failed(number)
        | Resume::Unavailable(number)
        | Resume::ClockBehind(number) => Some(number),
        Resume::Trying | Resume::Lost => None,
    }
}

/// Local profile selection and opening state.
pub struct Me {
    /// `None` distinguishes a pending profile scan from an empty result.
    pub profiles: Option<Vec<Profile>>,
    pub opened: Option<Profile>,
    /// A profile operation is in progress.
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

/// A setting that applies immediately. Writes to the profile are serialized.
#[derive(Default)]
pub struct Setting<T> {
    pub now: T,
    /// The persisted value or the latest one submitted for persistence.
    asked: T,
    saving: Option<Ticket>,
    /// Error saving the selected value.
    pub problem: Option<ProfileProblem>,
}

impl<T: Clone + PartialEq> Setting<T> {
    fn loaded(value: T) -> Self {
        Self {
            now: value.clone(),
            asked: value,
            saving: None,
            problem: None,
        }
    }

    /// Coalesce changes while a save is in flight. Choosing a value again
    /// retries a failed save.
    fn next(&mut self, again: bool, ticket: Ticket) -> Option<T> {
        let changed = self.saving.is_none() && self.now != self.asked;
        (again || changed).then(|| self.submit(ticket))
    }

    /// The final value before shutdown, without waiting for an earlier acknowledgment.
    fn last(&mut self, ticket: Ticket) -> Option<T> {
        (self.now != self.asked).then(|| self.submit(ticket))
    }

    fn submit(&mut self, ticket: Ticket) -> T {
        (self.asked, self.saving) = (self.now.clone(), Some(ticket));
        self.now.clone()
    }

    /// Returns whether the result belongs to the save in progress.
    fn saved(&mut self, ticket: Ticket, result: Result<(), ProfileProblem>) -> bool {
        if self.saving.take_if(|t| *t == ticket).is_none() {
            return false;
        }
        // A superseded save cannot settle the latest selection.
        let newest = self.now == self.asked;
        self.problem = result.err().filter(|_| newest);
        true
    }
}

/// The profile bio and its editor.
#[derive(Default)]
pub struct Status {
    /// Last value the worker loaded or saved.
    saved: String,
    /// A failed directory sync can leave the attempted value on disk.
    uncertain: bool,
    /// Editor text. It outlives the settings page and moves between windows.
    pub text: String,
    /// The submitted value. One save at a time keeps the results in order.
    saving: Option<(Ticket, String)>,
    pub problem: Option<StatusProblem>,
}

impl Status {
    /// A changed or unconfirmed status can be saved once the worker is idle.
    pub fn can_save(&self) -> bool {
        self.saving.is_none() && (self.uncertain || self.text != self.saved)
    }

    pub fn write(&mut self, text: &str) {
        if self.text != text {
            self.text = text.to_owned();
            self.problem = None;
        }
    }
}

/// State of a conversation history search.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Finding {
    #[default]
    Idle,
    /// Reject queries exceeding the worker's input limit.
    TooLong,
    Waiting,
    Done,
    Failed(Problem),
}

/// Search results belong to a single chat and query generation.
#[derive(Default)]
pub struct Search {
    pub chat: Option<ChatId>,
    pub text: String,
    ticket: Option<Ticket>,
    pub state: Finding,
    /// Results in reverse chronological order.
    pub rows: Vec<Row>,
    /// The result limit truncated the matches.
    pub more: bool,
    /// Unreadable records were excluded from the search.
    pub incomplete: bool,
}

pub fn too_long(text: &str) -> bool {
    text.trim()
        .chars()
        .nth(crate::link::MAX_QUERY_CHARS)
        .is_some()
}

impl Search {
    /// Accept a response only once and only for the current chat and search ticket.
    fn settle(&mut self, chat: ChatId, ticket: Ticket) -> bool {
        self.chat == Some(chat) && self.ticket.take_if(|t| *t == ticket).is_some()
    }
}

/// Verification value length in characters.
const VALUE: usize = 64;

/// Strip display spacing from codes and verification values. Preserve
/// unexpected characters so validation can reject malformed input.
fn bare(text: &str) -> String {
    let letters = text.chars().filter(|c| !c.is_whitespace());
    letters.map(|c| c.to_ascii_lowercase()).collect()
}

/// Progress of the local user's own code.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Inviting {
    #[default]
    Idle,
    Creating,
    /// Canceled by the user. Results sent before the worker confirms the
    /// cancellation are obsolete.
    Stopping,
}

/// Relay availability for Add Friend. A new check keeps the last result, so the
/// page neither jumps nor disables its buttons while working relays are checked.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Relays {
    /// Last result. Never `Checking`, and `None` before the first one.
    pub last: Option<RelayStatus>,
    pub checking: bool,
}

impl Relays {
    fn hear(&mut self, status: RelayStatus) {
        self.checking = status == RelayStatus::Checking;
        if !self.checking {
            self.last = Some(status);
        }
    }

    /// The worker has reported no check yet.
    pub fn unchecked(self) -> bool {
        self == Self::default()
    }

    /// Without a result the worker decides, because it can finish the check first.
    pub fn usable(self) -> bool {
        self.last.is_none_or(|last| last == RelayStatus::Ready)
    }
}

#[derive(Default)]
pub struct Talks {
    pub me: Me,
    pub look: Setting<Appearance>,
    pub keys: Setting<Keys>,
    pub media: Setting<MediaSettings>,
    pub agents: Agents,
    /// Shared with the rows, which read their pixels while they are drawn.
    pub previews: Rc<RefCell<Previews>>,
    pub status: Status,
    pub search: Search,
    pub chats: Vec<Chat>,
    talks: HashMap<ChatId, Talk>,
    pub invitation: Option<Invitation>,
    pub contact_limit: Option<usize>,
    pub relays: Relays,
    pub inviting: Inviting,
    /// Failure from the most recent invitation attempt.
    pub no_invitation: Option<Problem>,
    pub requests: Vec<Request>,
    /// Keep each pending decision with its request. The worker can report `Gone`
    /// for either choice after the request leaves the list.
    answering: Vec<(Request, bool)>,
    /// Outcome of the last acceptance without a confirmed friendship. It also keeps
    /// Add Friend open, where a pending contact can be retried.
    pub unmade: Option<(Request, Answered)>,
    pub joining: Joining,
    /// Contacts saved before both sides confirmed. They have no chat and no permissions.
    pub unfinished: Vec<Unfinished>,
    /// Action numbers sent to the worker and not yet answered.
    resumed: Vec<u64>,
    pub calls: Calls,
    /// Shared with the windows, which read the pixels while they draw.
    pub screen: Rc<RefCell<Screen>>,
    /// Shared with the rows, which read the frames while they draw.
    pub clips: Rc<RefCell<Clips>>,
    tickets: u64,
}

/// Changes produced by one worker event. The UI refreshes only affected models.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Change {
    /// Local profile or connection state changed.
    pub me: bool,
    /// Appearance or persistence status changed.
    pub look: bool,
    /// Shortcuts or their save result changed.
    pub keys: bool,
    /// Download and playback settings or their save result changed.
    pub media: bool,
    /// Agent session, permissions, request or draft changed.
    pub agents: bool,
    /// The decoder answered, so the next picture can be requested.
    pub pictures: bool,
    /// The watched screen sent a picture, and whether it can be drawn.
    pub screen: Option<bool>,
    /// State, position or frame of the open clip.
    pub clip: bool,
    /// The profile bio or its save result changed.
    pub status: bool,
    pub chats: bool,
    pub talk: Option<ChatId>,
    /// Older rows were prepended. Preserve the current scroll anchor.
    pub older: bool,
    /// An incoming offer was added or resolved.
    pub offers: bool,
    /// Scroll to the newest row after a local submission succeeds.
    pub sent: bool,
    /// Chat whose draft write completed.
    pub kept: Option<ChatId>,
    /// Contact change that requires an error notice.
    pub unmanaged: Option<ChatId>,
    pub search: bool,
    pub invite: bool,
    pub joined: Option<ChatId>,
    pub call: bool,
    /// Worker shutdown completed.
    pub stopped: bool,
}

impl Talks {
    pub fn chat(&self, id: ChatId) -> Option<&Chat> {
        self.chats.iter().find(|c| c.id == id)
    }

    pub fn talk(&mut self, id: ChatId) -> &mut Talk {
        self.talks.entry(id).or_default()
    }

    /// Reapplying a selection retries a failed save without changing the displayed theme.
    pub fn choose_look(&mut self, value: Appearance) -> Option<Ask> {
        let again = self.look.problem.take().is_some();
        self.look.now = value;
        self.save_look(again)
    }

    pub fn next_look(&mut self) -> Option<Ask> {
        self.save_look(false)
    }

    fn save_look(&mut self, again: bool) -> Option<Ask> {
        let ticket = self.ticket()?;
        let value = self.look.next(again, ticket)?;
        Some(Ask::SetAppearance { ticket, value })
    }

    /// Saving the same shortcuts again retries a failed save.
    pub fn choose_keys(&mut self, value: Keys) -> Option<Ask> {
        let again = self.keys.problem.take().is_some();
        self.keys.now = value;
        self.save_keys(again)
    }

    pub fn next_keys(&mut self) -> Option<Ask> {
        self.save_keys(false)
    }

    fn save_keys(&mut self, again: bool) -> Option<Ask> {
        let ticket = self.ticket()?;
        let value = self.keys.next(again, ticket)?.entries().to_vec();
        Some(Ask::SetKeys { ticket, value })
    }

    /// Saving the same choice again retries a failed save.
    pub fn choose_media(&mut self, value: MediaSettings) -> Option<Ask> {
        let again = self.media.problem.take().is_some();
        self.media.now = value;
        self.save_media(again)
    }

    pub fn next_media(&mut self) -> Option<Ask> {
        self.save_media(false)
    }

    fn save_media(&mut self, again: bool) -> Option<Ask> {
        let ticket = self.ticket()?;
        let value = self.media.next(again, ticket)?;
        Some(Ask::SetMedia { ticket, value })
    }

    /// Settings to hand over before shutdown.
    pub fn last_settings(&mut self) -> Vec<Ask> {
        let Some(ticket) = self.ticket() else {
            return Vec::new();
        };
        let look = self.look.last(ticket);
        let keys = self.keys.last(ticket);
        let media = self.media.last(ticket);
        let look = look.map(|value| Ask::SetAppearance { ticket, value });
        let keys = keys.map(|keys| Ask::SetKeys {
            ticket,
            value: keys.entries().to_vec(),
        });
        let media = media.map(|value| Ask::SetMedia { ticket, value });
        look.into_iter().chain(keys).chain(media).collect()
    }

    /// A ticket for a profile command. None before a profile is open.
    fn ticket(&mut self) -> Option<Ticket> {
        self.me.opened.as_ref()?;
        self.tickets += 1;
        Some(Ticket(self.tickets))
    }

    /// Submit the edited status. An empty value clears it.
    pub fn save_status(&mut self) -> Option<Ask> {
        let status = &mut self.status;
        if self.me.opened.is_none() || !status.can_save() {
            return None;
        }
        // The field replaces a pasted line feed with a space and keeps the
        // carriage return of a Windows line break.
        status.text = status.text.replace('\r', "").trim().to_owned();
        status.problem = None;
        if !status.uncertain && status.text == status.saved {
            return None;
        }
        if !valid_status(&status.text) {
            status.problem = Some(StatusProblem::Invalid);
            return None;
        }
        self.tickets += 1;
        let (ticket, value) = (Ticket(self.tickets), status.text.clone());
        status.saving = Some((ticket, value.clone()));
        Some(Ask::SetStatus { ticket, value })
    }

    pub fn older(&mut self, id: ChatId) -> Option<Ask> {
        let talk = self.talk(id);
        if !talk.more || talk.loading {
            return None;
        }
        talk.loading = true;
        Some(Ask::Older(id))
    }

    /// A new query supersedes the previous search in the worker.
    pub fn search(&mut self, chat: ChatId, text: &str) -> Option<Ask> {
        let text = text.trim();
        let search = &self.search;
        let failed = matches!(search.state, Finding::Failed(_));
        if search.chat == Some(chat) && search.text == text && !failed {
            return None;
        }
        let end = self.end_search();
        if text.is_empty() {
            return end;
        }
        if too_long(text) {
            self.search.state = Finding::TooLong;
            return end;
        }
        // A replacement query implicitly cancels the previous search.
        self.tickets += 1;
        let ticket = Ticket(self.tickets);
        self.search = Search {
            chat: Some(chat),
            text: text.into(),
            ticket: Some(ticket),
            state: Finding::Waiting,
            ..Search::default()
        };
        let text = text.into();
        Some(Ask::Search { chat, ticket, text })
    }

    /// Clear local results and cancel the search only if a job is still pending.
    pub fn end_search(&mut self) -> Option<Ask> {
        let search = std::mem::take(&mut self.search);
        let chat = search.chat.filter(|_| search.ticket.is_some())?;
        self.tickets += 1;
        let (ticket, text) = (Ticket(self.tickets), String::new());
        Some(Ask::Search { chat, ticket, text })
    }

    fn over(&mut self, id: ChatId) -> bool {
        let over = |chat: &Chat| chat.bond != Bond::Friend;
        self.chat(id).is_some_and(over) || self.talk(id).parting()
    }

    /// Allow one pending editor submission per chat. Keep its text editable until the local
    /// write succeeds, independently of messages already queued for delivery.
    pub fn submit(&mut self, id: ChatId) -> Option<Ask> {
        if self.over(id) {
            return None;
        }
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
        // The worker updates the draft and stores the message in the same transaction.
        talk.kept.rest.clear();
        let chat = id;
        Some(Ask::Send { chat, ticket, text })
    }

    /// Replace the staged attachment without initiating a transfer.
    pub fn attach(&mut self, id: ChatId, path: PathBuf) -> bool {
        let known = self.chat(id).is_some();
        if !known || self.over(id) {
            return false;
        }
        let parcel = &mut self.talk(id).parcel;
        if parcel.as_ref().is_some_and(Parcel::sending) {
            return false;
        }
        *parcel = Some(Parcel::new(path));
        true
    }

    /// Apply the metadata only if the selected path still matches the request.
    pub fn measured(&mut self, id: ChatId, path: &Path, size: Result<u64, FileProblem>) {
        let parcel = self.talk(id).parcel.as_mut();
        if let Some(parcel) = parcel.filter(|p| p.path == path) {
            parcel.size = size.ok();
            parcel.problem = parcel.problem.or(size.err());
        }
    }

    pub fn detach(&mut self, id: ChatId) {
        self.talk(id).parcel.take_if(|p| !p.sending());
    }

    /// Retain the attachment until the worker reports the local submission result.
    pub fn submit_file(&mut self, id: ChatId) -> Option<Ask> {
        if self.over(id) {
            return None;
        }
        let ticket = Ticket(self.tickets + 1);
        let parcel = self.talk(id).parcel.as_mut().filter(|p| p.ready())?;
        (parcel.ticket, parcel.problem) = (Some(ticket), None);
        let path = parcel.path.clone();
        self.tickets += 1;
        let chat = id;
        Some(Ask::SendFile { chat, ticket, path })
    }

    /// Accept a single response for the matching active offer.
    pub fn answer_file(&mut self, chat: ChatId, id: OfferId, answer: FileAnswer) -> Option<Ask> {
        let offer = self.open_offer(chat, id)?;
        (offer.answered, offer.problem) = (true, None);
        Some(Ask::AnswerFile {
            chat,
            offer: id,
            answer,
        })
    }

    pub fn no_folder(&mut self, chat: ChatId, id: OfferId) {
        if let Some(offer) = self.open_offer(chat, id) {
            offer.problem = Some(FileProblem::Folder);
        }
    }

    fn open_offer(&mut self, chat: ChatId, id: OfferId) -> Option<&mut Offer> {
        let offer = self.talk(chat).offer.as_mut();
        offer.filter(|o| o.id == id && !o.answered)
    }

    /// Offers have no history row yet. Track visibility separately for the chat list.
    pub fn has_new_offer(&self, id: ChatId) -> bool {
        let offer = self.talks.get(&id).and_then(|t| t.offer.as_ref());
        offer.is_some_and(|o| !o.seen)
    }

    pub fn see_offer(&mut self, id: ChatId) -> bool {
        let offer = self.talk(id).offer.as_mut();
        offer.is_some_and(|o| !std::mem::replace(&mut o.seen, true))
    }

    /// Record the latest visible row when the focused conversation reaches the bottom.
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
        if code.is_empty() || self.joining.ticket().is_some() {
            return None;
        }
        self.tickets += 1;
        let ticket = Ticket(self.tickets);
        self.joining = Joining::Looking(ticket);
        Some(Ask::Join { ticket, code })
    }

    pub fn stop_joining(&mut self) -> Option<Ask> {
        let (Joining::Looking(ticket) | Joining::Asked(ticket)) = self.joining else {
            return None;
        };
        self.joining = Joining::Stopping(ticket);
        Some(Ask::StopJoining { ticket })
    }

    /// Authorize one more attempt with a pending contact. The worker accepts
    /// each action number once, so a repeated click must not send it again.
    pub fn resume(&mut self, id: u64) -> Option<Ask> {
        let person = self.unfinished.iter().find(|p| p.id == id)?;
        let number = number(person.state)?;
        if self.me.connection != Connection::Online || self.resumed.contains(&number) {
            return None;
        }
        self.resumed.push(number);
        Some(Ask::ResumePairing(number))
    }

    pub fn is_resuming(&self, person: &Unfinished) -> bool {
        let trying = match number(person.state) {
            Some(number) => self.resumed.contains(&number),
            None => person.state == Resume::Trying,
        };
        trying && self.me.connection == Connection::Online
    }

    pub fn invite(&mut self) -> Option<Ask> {
        if self.inviting != Inviting::Idle {
            return None;
        }
        (self.no_invitation, self.unmade) = (None, None);
        self.inviting = Inviting::Creating;
        Some(Ask::Invite)
    }

    pub fn stop_inviting(&mut self) -> Option<Ask> {
        if self.inviting != Inviting::Creating {
            return None;
        }
        self.inviting = Inviting::Stopping;
        Some(Ask::StopInviting)
    }

    /// Flag duplicate display names without treating them as proof of identity.
    pub fn has_namesake(&self, chat: &Chat) -> bool {
        let friends = self.chats.iter().filter(|c| c.bond == Bond::Friend);
        let mut others = friends.filter(|c| c.id != chat.id);
        others.any(|c| same_name(&c.name, &chat.name))
    }

    /// Serialize contact changes and skip operations that would leave the contact unchanged.
    pub fn manage(&mut self, id: ChatId, change: Management) -> Option<Ask> {
        let chat = self.chat(id)?;
        let change = match (change, chat.bond) {
            (Management::Rename(name), Bond::Friend) => {
                // Remove a redundant alias so future peer name changes remain visible.
                let name = Some(name.trim()).filter(|name| *name != chat.given);
                let name = name.unwrap_or_default();
                let now = Some(chat.name.as_str()).filter(|now| *now != chat.given);
                if name == now.unwrap_or_default() {
                    self.talk(id).unmanaged = None;
                    return None;
                }
                Management::Rename(name.into())
            }
            (Management::Remove, Bond::Friend) => Management::Remove,
            (Management::Block, Bond::Friend | Bond::Removed) => Management::Block,
            (Management::Unblock, Bond::Blocked) => Management::Unblock,
            _ => return None,
        };
        let ticket = Ticket(self.tickets + 1);
        let talk = self.talk(id);
        if talk.managing() {
            return None;
        }
        (talk.managing, talk.unmanaged) = (Some((ticket, change.clone())), None);
        self.tickets += 1;
        Some(Ask::Manage {
            chat: id,
            ticket,
            change,
        })
    }

    /// Clear the previous comparison and retrieve the stored value for this friendship.
    pub fn compare(&mut self, chat: ChatId) -> Option<Ask> {
        if self.chat(chat)?.bond != Bond::Friend {
            return None;
        }
        let talk = self.talk(chat);
        talk.compared = Compared::Idle;
        talk.value.clear();
        Some(Ask::Compare(chat))
    }

    pub fn has_rival(&self, request: &Request) -> bool {
        let mut others = self.requests.iter().filter(|r| r.id != request.id);
        others.any(|r| same_name(&r.name, &request.name))
    }

    pub fn already_connected(&self, request: &Request) -> bool {
        matches!(request.known, RequestMatch::SameKey(id) if self.connected(id))
    }

    /// Requests without a final answer, newest first. The worker drops a request
    /// from its list as soon as the answer starts, so take those from the answers
    /// in progress. They stay pending until the result arrives.
    pub fn pending_requests(&self) -> Vec<&Request> {
        let started = self.answering.iter().map(|(r, _)| r);
        let started = started.filter(|a| !self.requests.iter().any(|r| r.id == a.id));
        let mut all: Vec<_> = self.requests.iter().chain(started).collect();
        all.sort_by_key(|r| std::cmp::Reverse(r.id.0));
        all
    }

    /// Keep the original identity warning visible until the result arrives.
    pub fn displayed_request(&self, id: RequestId) -> Option<&Request> {
        self.pending_requests().into_iter().find(|r| r.id == id)
    }

    pub fn answering(&self, id: RequestId) -> bool {
        self.answering.iter().any(|(r, _)| r.id == id)
    }

    pub fn answer(&mut self, id: RequestId, accept: bool) -> Option<Ask> {
        if self.answering(id) {
            return None;
        }
        let request = self.requests.iter().find(|r| r.id == id)?;
        if accept && self.already_connected(request) {
            return None;
        }
        self.answering.push((request.clone(), accept));
        // Declining another request must preserve an earlier acceptance warning.
        if accept {
            self.unmade = None;
        }
        Some(Ask::Answer {
            request: id,
            accept,
        })
    }

    fn connected(&self, id: ChatId) -> bool {
        self.chat(id)
            .is_some_and(|c| c.bond == Bond::Friend && c.presence == Presence::Online)
    }

    /// Require an available call slot and a connected friend.
    pub fn can_call(&self, id: ChatId) -> bool {
        self.me.connection == Connection::Online
            && self.calls.free()
            && self.connected(id)
            && !self.talks.get(&id).is_some_and(Talk::parting)
    }

    pub fn call(&mut self, chat: ChatId) -> Option<Ask> {
        if !self.can_call(chat) {
            return None;
        }
        self.tickets += 1;
        let ticket = Ticket(self.tickets);
        self.calls.start(CallId::Mine(ticket), chat);
        Some(Ask::Call { chat, ticket })
    }

    /// Validate the peer's verification value before requesting a comparison.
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

    /// Serialize draft writes per chat. During shutdown enqueue the final
    /// snapshot immediately because the UI may receive no further callbacks.
    pub fn keep_drafts(&mut self, last: bool) -> Vec<Ask> {
        let mut chats: Vec<_> = self.talks.keys().copied().collect();
        chats.sort_unstable_by_key(|chat| chat.0);
        let keep = |chat| self.keep_draft(chat, last);
        chats.into_iter().filter_map(keep).collect()
    }

    /// Submit edits accumulated while the previous draft was being saved.
    pub fn keep_next(&mut self, chat: ChatId) -> Option<Ask> {
        if !self.talk(chat).kept.due {
            return None;
        }
        self.keep_draft(chat, false)
    }

    fn keep_draft(&mut self, chat: ChatId, last: bool) -> Option<Ask> {
        let ticket = Ticket(self.tickets + 1);
        let talk = self.talk(chat);
        talk.kept.due = false;
        if talk.is_kept() {
            return None;
        }
        if talk.kept.asked.is_some() && !last {
            talk.kept.due = true;
            return None;
        }
        let text = worth(&talk.draft).to_owned();
        // Only the worker can resolve a concurrent send. Provide both the full
        // draft and the remainder keyed to that submission's ticket.
        let sending = talk.saving.as_ref().map(|saving| Sending {
            ticket: saving.ticket,
            rest: worth(&talk.rest()).into(),
        });
        let kept = &mut talk.kept;
        kept.text.clone_from(&text);
        kept.rest = sending.as_ref().map_or("", |s| &s.rest).to_owned();
        (kept.asked, kept.failed) = (Some(ticket), None);
        self.tickets += 1;
        Some(Ask::KeepDraft {
            chat,
            ticket,
            text,
            sending,
        })
    }

    pub fn keeping(&self) -> bool {
        self.talks.values().any(|talk| talk.kept.asked.is_some())
    }

    /// List chats whose unsaved text needs a warning before exit.
    pub fn unsaved(&self) -> Vec<&str> {
        let unsaved = |c: &&Chat| self.talks.get(&c.id).is_some_and(Talk::unsaved);
        let names = self.chats.iter().filter(unsaved);
        names.map(|c| c.name.as_str()).collect()
    }

    /// Once the worker thread exits, it cannot acknowledge pending writes. Keep unresolved
    /// submissions in the editor and retain unsaved draft warnings.
    pub fn lose_core(&mut self) {
        (self.me.connection, self.me.busy) = (Connection::Offline, false);
        for talk in self.talks.values_mut() {
            (talk.saving, talk.managing, talk.offer) = (None, None, None);
            if let Some(parcel) = &mut talk.parcel {
                parcel.ticket = None;
            }
        }
        self.search = Search::default();
        self.status.saving = None;
        self.agents.lose_core();
        self.clips.borrow_mut().close();
        (self.inviting, self.joining) = (Inviting::Idle, Joining::Idle);
        self.calls.lose();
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
                self.contact_limit = None;
                change.me = true;
            }
            Tell::ContactLimit(limit) => {
                self.contact_limit = Some(limit);
                change.invite = true;
            }
            Tell::Appearance(value) => {
                self.look = Setting::loaded(value);
                change.look = true;
            }
            Tell::AppearanceSaved { ticket, result } => {
                change.look = self.look.saved(ticket, result);
            }
            Tell::Keys(entries) => {
                self.keys = Setting::loaded(Keys::from_saved(entries));
                change.keys = true;
            }
            Tell::KeysSaved { ticket, result } => {
                change.keys = self.keys.saved(ticket, result);
            }
            Tell::Agent(event) => {
                self.agents.hear(event);
                change.agents = true;
            }
            Tell::Media(value) => {
                self.media = Setting::loaded(value);
                change.media = true;
            }
            Tell::MediaSaved { ticket, result } => {
                change.media = self.media.saved(ticket, result);
            }
            Tell::Preview { chat, row, result } => {
                change.pictures = true;
                if self.previews.borrow_mut().hear(chat, row, result) {
                    change.talk = Some(chat);
                }
            }
            Tell::ClipFormat {
                play,
                length_ms,
                sound,
            } => {
                let mut clips = self.clips.borrow_mut();
                change.clip = clips.hear_format(play, length_ms, sound);
            }
            Tell::Clip { play, state } => {
                change.clip = self.clips.borrow_mut().hear(play, state);
            }
            Tell::ClipFrame {
                play,
                frame,
                at_ms,
                picture,
            } => {
                let mut clips = self.clips.borrow_mut();
                change.clip = clips.hear_frame(play, frame, at_ms, picture);
            }
            Tell::Exported { chat, row, result } => {
                self.previews.borrow_mut().exported(chat, row, result);
                change.talk = Some(chat);
            }
            Tell::Status(value) => {
                self.status = Status {
                    text: value.clone(),
                    saved: value,
                    ..Status::default()
                };
                change.status = true;
            }
            Tell::StatusSaved { ticket, result } => {
                let status = &mut self.status;
                if let Some((_, sent)) = status.saving.take_if(|(t, _)| *t == ticket) {
                    // Text typed while the save was running stays in the editor.
                    let edited = status.text != sent;
                    match result {
                        Ok(value) => {
                            if !edited {
                                status.text.clone_from(&value);
                            }
                            status.saved = value;
                            status.uncertain = false;
                        }
                        Err(why) => {
                            status.uncertain |= matches!(why, StatusProblem::Storage(_));
                            status.problem = Some(why);
                        }
                    }
                    change.status = true;
                }
            }
            Tell::NotOpened(why) => {
                (self.me.busy, self.me.problem) = (false, Some(why));
                change.me = true;
            }
            Tell::Connection(connection) => {
                self.me.connection = connection;
                change.me = true;
                // The page already says that the profile is offline.
                let failed =
                    connection == Connection::Offline && self.no_invitation.take().is_some();
                change.invite = failed || !self.unfinished.is_empty();
            }
            Tell::Unfinished(answered, people) => {
                // The report for one click can arrive while another is still queued.
                // Release a number only when it was answered or is no longer offered.
                self.resumed.retain(|n| {
                    Some(*n) != answered && people.iter().any(|p| number(p.state) == Some(*n))
                });
                self.unfinished = people;
                change.invite = true;
            }
            Tell::Chats(chats) => {
                self.chats = chats;
                // Requests depend on presence. Pending rows compare names with chats.
                change.invite = !self.requests.is_empty() || !self.unfinished.is_empty();
                for chat in self.chats.iter().filter(|c| c.bond != Bond::Friend) {
                    if let Some(talk) = self.talks.get_mut(&chat.id) {
                        talk.part();
                    }
                }
                change.chats = true;
            }
            Tell::Managed {
                chat,
                ticket,
                result,
            } => {
                let talk = self.talk(chat);
                if let Some((_, asked)) = talk.managing.take_if(|(t, _)| *t == ticket) {
                    change.talk = Some(chat);
                    if let Err(why) = result {
                        talk.unmanaged = Some((asked, why));
                        change.unmanaged = Some(chat);
                    }
                    change.search = self.search.chat == Some(chat);
                }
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
                // Merge by row identity. Reopened chats and recovered writes may
                // already have populated part of the page.
                for row in rows {
                    put(&mut talk.rows, row);
                }
            }
            Tell::Row { chat, row } => {
                let talk = self.talk(chat);
                // Defer unloaded conversations to their initial history page.
                if talk.open {
                    put(&mut talk.rows, row);
                    change.talk = Some(chat);
                }
            }
            Tell::Saved { chat, ticket } => {
                let talk = self.talk(chat);
                if let Some(saved) = talk.settle(ticket) {
                    // Remove the submitted span only if later edits left it intact.
                    if let Some(place) = saved.place {
                        talk.draft.replace_range(place, "");
                    }
                    talk.kept.text = std::mem::take(&mut talk.kept.rest);
                    (talk.kept.failed, talk.kept.lost) = (None, None);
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
            Tell::FileSent { chat, ticket } => {
                let parcel = &mut self.talk(chat).parcel;
                if parcel.take_if(|p| p.ticket == Some(ticket)).is_some() {
                    change.talk = Some(chat);
                    change.sent = true;
                }
            }
            Tell::FileRefused { chat, ticket, why } => {
                let parcel = self.talk(chat).parcel.as_mut();
                if let Some(parcel) = parcel.filter(|p| p.ticket == Some(ticket)) {
                    (parcel.ticket, parcel.problem) = (None, Some(why));
                    change.talk = Some(chat);
                }
            }
            Tell::FileOffer {
                chat,
                offer,
                name,
                size,
            } => {
                self.talk(chat).offer = Some(Offer {
                    id: offer,
                    name,
                    size,
                    answered: false,
                    problem: None,
                    seen: false,
                });
                change.talk = Some(chat);
                change.offers = true;
            }
            Tell::FileNotSaved { chat, offer, why } => {
                let open = self.talk(chat).offer.as_mut();
                if let Some(open) = open.filter(|o| o.id == offer) {
                    (open.answered, open.problem) = (false, Some(why));
                    change.talk = Some(chat);
                }
            }
            Tell::FileGone { chat, offer } => {
                let open = &mut self.talk(chat).offer;
                if open.take_if(|o| o.id == offer).is_some() {
                    change.talk = Some(chat);
                    change.offers = true;
                }
            }
            Tell::Draft { chat, text } => {
                let talk = self.talk(chat);
                (talk.draft, talk.kept.text) = (text.clone(), text);
            }
            Tell::DraftUnavailable { chat, why } => {
                self.talk(chat).kept.lost = Some(why);
            }
            Tell::DraftKept {
                chat,
                ticket,
                result,
            } => {
                let kept = &mut self.talk(chat).kept;
                if kept.asked.take_if(|t| *t == ticket).is_some() {
                    kept.failed = result.err();
                    if kept.failed.is_some() {
                        kept.rest.clear();
                    } else {
                        kept.lost = None;
                    }
                    change.kept = Some(chat);
                }
            }
            Tell::OutboxPaused { chat, why } => {
                change.talk = Some(chat);
                self.talk(chat).paused = why;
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
            Tell::Found {
                chat,
                ticket,
                rows,
                more,
                incomplete,
            } => {
                if self.search.settle(chat, ticket) {
                    (self.search.rows, self.search.more) = (rows, more);
                    self.search.incomplete = incomplete;
                    self.search.state = Finding::Done;
                    change.search = true;
                }
            }
            Tell::NotSearched { chat, ticket, why } => {
                if self.search.settle(chat, ticket) {
                    self.search.state = Finding::Failed(why);
                    change.search = true;
                }
            }
            Tell::Relays(status) => {
                let before = self.relays;
                self.relays.hear(status);
                change.invite = self.relays != before;
            }
            // The worker withdraws this code when it handles the cancellation.
            Tell::Invitation(Some(_)) | Tell::NoInvitation(_)
                if self.inviting == Inviting::Stopping => {}
            Tell::Invitation(invitation) => {
                // Expiry of the previous invitation does not finish a pending replacement.
                if invitation.is_some() {
                    self.inviting = Inviting::Idle;
                }
                self.no_invitation = None;
                self.invitation = invitation;
                change.invite = true;
            }
            Tell::InvitationCanceled => {
                self.inviting = Inviting::Idle;
                change.invite = true;
            }
            Tell::NoInvitation(why) => {
                (self.inviting, self.no_invitation) = (Inviting::Idle, Some(why));
                change.invite = true;
            }
            Tell::Requests(requests) => {
                let known = |r: &Request| self.requests.iter().any(|old| old.id == r.id);
                // Clear a stale expiry notice only when a new request ID appears.
                if matches!(self.unmade, Some((_, Answered::Gone))) && !requests.iter().all(known) {
                    self.unmade = None;
                }
                self.requests = requests;
                change.chats = true;
                change.invite = true;
            }
            Tell::Asked { ticket } => {
                if self.joining == Joining::Looking(ticket) {
                    self.joining = Joining::Asked(ticket);
                    change.invite = true;
                }
            }
            Tell::Joined { ticket, result } => {
                if self.joining.ticket() == Some(ticket) {
                    let mine = self.joining == Joining::Stopping(ticket);
                    self.joining = match result {
                        // The pending row reports this outcome and offers the retry.
                        Ok(_) | Err(CodeProblem::Pending) => Joining::Idle,
                        Err(CodeProblem::Stopped) if mine => Joining::Idle,
                        Err(why) => Joining::Failed(why),
                    };
                    change.joined = result.ok();
                    change.invite = true;
                }
            }
            Tell::Call(state) => {
                self.calls.hear(state);
                change.call = true;
            }
            Tell::CallClosing(call) => change.call = self.calls.closing(call),
            Tell::Sound { call, mic, speaker } => {
                change.call = self.calls.hear_sound(call, mic, speaker);
            }
            Tell::CallEnded { call, why } => {
                change.call = self.calls.hear_end(call, why);
            }
            Tell::Sharing { call, state } => {
                change.call = self.calls.hear_sharing(call, state);
            }
            Tell::ScreenFrame {
                call,
                share,
                frame,
                picture,
            } => {
                let mut screen = self.screen.borrow_mut();
                change.screen = screen.hear((call, share), frame, picture);
            }
            Tell::Answered { request, how } => {
                let at = self.answering.iter().position(|(r, _)| r.id == request);
                let answered = at.map(|at| self.answering.remove(at));
                match how {
                    Answered::Accepted(chat) => change.joined = Some(chat),
                    Answered::Declined | Answered::AlreadyConnected => {}
                    Answered::Gone
                    | Answered::ContactLimit
                    | Answered::Pending
                    | Answered::Uncertain => {
                        if let Some((request, true)) = answered {
                            self.unmade = Some((request, how));
                        }
                    }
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
    use crate::keys::{Action, Chord};
    use crate::link::KeyEntry;
    use crate::link::Management::{Block, Remove, Rename, Unblock};
    use crate::link::{Body, CallEnd, Delivery, Device, FileState, Layout, Route};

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

    /// Simulate an editor replacement at a byte selection.
    fn put_in(talks: &mut Talks, selected: Range<usize>, text: &str) {
        let talk = talks.talk(FRIEND);
        let mut draft = talk.draft().to_owned();
        draft.replace_range(selected.clone(), text);
        let cursor = selected.start + text.len();
        talk.edit(draft, selected, cursor);
    }

    /// Delete `length` bytes immediately before the caret.
    fn erase(talks: &mut Talks, cursor: usize, length: usize) {
        let talk = talks.talk(FRIEND);
        let (mut draft, start) = (talk.draft().to_owned(), cursor - length);
        draft.replace_range(start..cursor, "");
        talk.edit(draft, cursor..cursor, start);
    }

    /// Compute the remaining draft after edits and a successful send acknowledgment.
    fn left_after(text: &str, edits: impl FnOnce(&mut Talks)) -> String {
        let (mut talks, chat) = (opened(0..1), FRIEND);
        let ticket = submit(&mut talks, text);
        edits(&mut talks);
        assert!(talks.hear(Tell::Saved { chat, ticket }).sent);
        let left = talks.talk(FRIEND).draft().to_owned();
        // Duplicate acknowledgments are idempotent.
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
        // Replacing the complete selection invalidates the previously submitted range.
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
        // Exercise edits inside the submitted range.
        let shorter = |t: &mut Talks| {
            erase(t, 2, 1);
            put_in(t, 1..1, "ood");
        };
        assert_eq!(left_after("go", shorter), "good");
        assert_eq!(left_after("go", |t| put_in(t, 1..1, "o")), "goo");
        // The selection crosses from newly typed text into the submitted range.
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
        // Cover inconsistent undo positions and invalid UTF-8 byte boundaries.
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
        // Recovery of one error must leave the other visible.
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
        // A recovered write can precede the loaded page.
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
        assert!(talks.me.create("\u{00a0}\u{3000}").is_none());
        assert!(talks.me.create(" Alpha ") == Some(Ask::CreateProfile("Alpha".into())));
        assert!(talks.me.open(me.id).is_none(), "one at a time");
        // The profile list can change during an asynchronous open.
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
            known: RequestMatch::New,
            name: name.into(),
            at: 0,
        }
    }

    #[test]
    fn a_connected_request_can_wait_or_be_declined() {
        let mut talks = Talks::default();
        let mut request = asking(1, "Alpha");
        request.known = RequestMatch::SameKey(FRIEND);
        talks.hear(Tell::Requests(vec![request.clone()]));
        let status = |presence| {
            Tell::Chats(vec![Chat {
                presence,
                ..friend()
            }])
        };
        assert!(talks.hear(status(Presence::Online)).invite);
        assert!(talks.answer(request.id, true).is_none());
        assert!(talks.hear(status(Presence::Offline)).invite);
        assert!(talks.answer(request.id, true).is_some());
        talks.hear(status(Presence::Online));
        talks.hear(Tell::Answered {
            request: request.id,
            how: Answered::AlreadyConnected,
        });
        assert!(talks.unmade.is_none() && !talks.answering(request.id));
        assert!(talks.answer(request.id, false).is_some());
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
        // A request may leave the list before its outcome arrives.
        talks.hear(Tell::Requests(vec![]));
        let answered = |request, how| Tell::Answered { request, how };
        let change = talks.hear(answered(first.id, Answered::Uncertain));
        assert_eq!(change.joined, None);
        assert_eq!(talks.unmade, Some((first.clone(), Answered::Uncertain)));
        let change = talks.hear(answered(second.id, Answered::Accepted(FRIEND)));
        assert_eq!(change.joined, Some(FRIEND));
        assert!(!talks.answering(second.id));
        assert!(talks.answer(RequestId(9), true).is_none(), "unknown");
        assert!(talks.invite() == Some(Ask::Invite));
        assert_eq!(talks.unmade, None);
    }

    #[test]
    fn expired_request_notice_requires_an_attempt_to_accept() {
        let request = asking(1, "Bravo");
        for accept in [false, true] {
            let mut talks = Talks::default();
            talks.hear(Tell::Requests(vec![request.clone()]));
            assert!(talks.answer(request.id, accept).is_some());
            talks.hear(Tell::Requests(vec![]));
            assert_eq!(talks.displayed_request(request.id), Some(&request));
            assert!(talks.answer(request.id, true).is_none());
            let change = talks.hear(Tell::Answered {
                request: request.id,
                how: Answered::Gone,
            });
            assert!(change.invite);
            assert_eq!(change.joined, None);
            assert!(!talks.answering(request.id));
            assert!(talks.displayed_request(request.id).is_none());
            let expected = accept.then(|| (request.clone(), Answered::Gone));
            assert_eq!(talks.unmade, expected);
        }
    }

    #[test]
    fn declining_an_expired_request_preserves_an_unrelated_acceptance_warning() {
        let (first, second) = (asking(1, "Bravo"), asking(2, "Charlie"));
        let warning = || Tell::Answered {
            request: first.id,
            how: Answered::Uncertain,
        };
        for answer_pending in [true, false] {
            let mut talks = Talks::default();
            talks.hear(Tell::Requests(vec![first.clone(), second.clone()]));
            assert!(talks.answer(first.id, true).is_some());
            if !answer_pending {
                talks.hear(warning());
            }
            assert!(talks.answer(second.id, false).is_some());
            if answer_pending {
                talks.hear(warning());
            }
            talks.hear(Tell::Answered {
                request: second.id,
                how: Answered::Gone,
            });
            assert_eq!(talks.unmade, Some((first.clone(), Answered::Uncertain)));
        }
    }

    #[test]
    fn a_request_that_was_too_late_is_forgotten_when_somebody_asks_again() {
        let ask = |id| Request {
            id: RequestId(id),
            known: RequestMatch::New,
            name: "Bravo".into(),
            at: 0,
        };
        for (how, stays) in [
            (Answered::Gone, false),
            (Answered::Uncertain, true),
            (Answered::ContactLimit, true),
        ] {
            let mut talks = Talks::default();
            talks.hear(Tell::Requests(vec![ask(1), ask(2)]));
            assert!(talks.answer(RequestId(1), true).is_some());
            talks.hear(Tell::Answered {
                request: RequestId(1),
                how,
            });
            // Existing request IDs do not indicate a retry.
            talks.hear(Tell::Requests(vec![ask(2)]));
            assert_eq!(talks.unmade, Some((ask(1), how)));
            talks.hear(Tell::Requests(vec![ask(2), ask(3)]));
            assert_eq!(talks.unmade.is_some(), stays);
        }
    }

    #[test]
    fn a_new_check_keeps_the_last_relay_result() {
        use RelayStatus::{Checking, Empty, Ready, Unavailable, Unreachable};
        let mut talks = Talks::default();
        assert!(talks.relays.unchecked() && talks.relays.usable());
        // The worker finishes the first check before it creates a code.
        assert!(talks.hear(Tell::Relays(Checking)).invite);
        assert!(!talks.relays.unchecked() && talks.relays.usable());
        for failure in [Empty, Unavailable, Unreachable] {
            for (status, checking) in [(failure, false), (Checking, true)] {
                assert!(talks.hear(Tell::Relays(status)).invite);
                assert_eq!(talks.relays.last, Some(failure));
                assert_eq!(talks.relays.checking, checking);
                assert!(!talks.relays.usable(), "{failure:?}");
            }
            assert!(talks.hear(Tell::Relays(Ready)).invite);
            assert!(talks.hear(Tell::Relays(Checking)).invite);
            assert!(
                talks.relays.usable(),
                "working relays are only checked again"
            );
            assert!(
                !talks.hear(Tell::Relays(Checking)).invite,
                "nothing changed"
            );
        }
    }

    #[test]
    fn one_code_is_made_at_a_time() {
        let mut talks = Talks::default();
        assert!(talks.invite().is_some());
        assert!(talks.invite().is_none());
        talks.hear(Tell::Invitation(None));
        assert!(talks.invite().is_none(), "only the last one has ended");
        let (code, expires) = ("0a1b".into(), 0);
        talks.hear(Tell::Invitation(Some(Invitation { code, expires })));
        assert!(talks.invite().is_some());
        talks.hear(Tell::NoInvitation(Problem::NotConnected));
        assert!(talks.invite().is_some(), "it can be tried again");
        assert!(talks.hear(Tell::InvitationCanceled).invite);
        assert!(talks.invite().is_some());
        talks.lose_core();
        assert_eq!(talks.inviting, Inviting::Idle);
    }

    #[test]
    fn a_canceled_code_never_appears() {
        let code = || {
            let (code, expires) = ("0a1b".into(), 0);
            Tell::Invitation(Some(Invitation { code, expires }))
        };
        // The worker can finish creation before it receives the cancellation.
        for late in [
            vec![],
            vec![code(), Tell::Invitation(None)],
            vec![Tell::NoInvitation(Problem::NotConnected)],
        ] {
            let mut talks = Talks::default();
            assert!(talks.stop_inviting().is_none(), "nothing to cancel");
            assert!(talks.invite().is_some());
            assert!(talks.stop_inviting() == Some(Ask::StopInviting));
            assert!(talks.stop_inviting().is_none(), "once is enough");
            for tell in late {
                talks.hear(tell);
                assert!(talks.invitation.is_none() && talks.no_invitation.is_none());
                assert!(talks.invite().is_none(), "the worker has not confirmed yet");
            }
            assert!(talks.hear(Tell::InvitationCanceled).invite);
            assert!(talks.invite().is_some());
            talks.hear(code());
            assert!(talks.invitation.is_some());
        }
    }

    #[test]
    fn going_offline_replaces_the_failure_to_create_a_code() {
        let mut talks = Talks::default();
        talks.hear(Tell::Connection(Connection::Online));
        assert!(talks.invite().is_some());
        talks.hear(Tell::NoInvitation(Problem::NotConnected));
        assert!(talks.no_invitation.is_some());
        assert!(talks.hear(Tell::Connection(Connection::Offline)).invite);
        assert!(talks.no_invitation.is_none());
    }

    #[test]
    fn a_code_is_sent_without_the_spaces_that_group_it() {
        let mut talks = Talks::default();
        assert!(talks.join(" \n").is_none());
        let (ticket, code) = join(&mut talks, " 0a1B\u{a0}2c3d\n4e");
        assert_eq!(code, "0a1b2c3d4e");
        assert!(talks.join("5f").is_none(), "one at a time");
        let result = Err(CodeProblem::Uncertain);
        assert!(talks.hear(Tell::Joined { ticket, result }).invite);
        assert_eq!(talks.joining, Joining::Failed(CodeProblem::Uncertain));
        // Preserve zero-width characters for rejection by the invitation parser.
        assert_eq!(join(&mut talks, "5f\u{200b}").1, "5f\u{200b}");
    }

    fn join(talks: &mut Talks, code: &str) -> (Ticket, String) {
        match talks.join(code) {
            Some(Ask::Join { ticket, code }) => (ticket, code),
            _ => panic!("not sent"),
        }
    }

    #[test]
    fn a_request_is_sent_only_once_it_has_arrived() {
        let mut talks = Talks::default();
        let (ticket, _) = join(&mut talks, "5f");
        assert_eq!(talks.joining, Joining::Looking(ticket));
        let other = Ticket(ticket.0 + 1);
        assert!(!talks.hear(Tell::Asked { ticket: other }).invite);
        assert_eq!(talks.joining, Joining::Looking(ticket));
        assert!(talks.hear(Tell::Asked { ticket }).invite);
        assert_eq!(talks.joining, Joining::Asked(ticket));
        let result = Ok(FRIEND);
        assert_eq!(
            talks.hear(Tell::Joined { ticket, result }).joined,
            result.ok()
        );
        assert_eq!(talks.joining, Joining::Idle);
        // A resolved request ignores subsequent responses.
        let result = Err(CodeProblem::Declined);
        for late in [Tell::Asked { ticket }, Tell::Joined { ticket, result }] {
            assert_eq!(talks.hear(late), Change::default());
            assert_eq!(talks.joining, Joining::Idle);
        }
        assert!(talks.stop_joining().is_none());
    }

    #[test]
    fn stopping_a_request_waits_for_how_it_really_ended() {
        for arrived in [false, true] {
            for (result, after) in [
                (Err(CodeProblem::Stopped), Joining::Idle),
                (Ok(FRIEND), Joining::Idle),
                (
                    Err(CodeProblem::Uncertain),
                    Joining::Failed(CodeProblem::Uncertain),
                ),
            ] {
                let mut talks = Talks::default();
                let (old, _) = join(&mut talks, "5f");
                let gone = Err(CodeProblem::NotFound);
                talks.hear(Tell::Joined {
                    ticket: old,
                    result: gone,
                });
                assert!(talks.stop_joining().is_none(), "nothing to stop");
                let (ticket, _) = join(&mut talks, "5f");
                assert_ne!(ticket, old);
                if arrived {
                    talks.hear(Tell::Asked { ticket });
                }
                assert!(talks.stop_joining() == Some(Ask::StopJoining { ticket }));
                assert!(talks.stop_joining().is_none(), "once is enough");
                assert!(talks.join("6a").is_none(), "not before the end");
                // Simulate a result queued before the cancellation reached the worker.
                talks.hear(Tell::Asked { ticket });
                talks.hear(Tell::Joined {
                    ticket: old,
                    result: Ok(ChatId(9)),
                });
                assert_eq!(talks.joining, Joining::Stopping(ticket));
                let change = talks.hear(Tell::Joined { ticket, result });
                assert_eq!((change.joined, talks.joining), (result.ok(), after));
                assert!(talks.join("6a").is_some());
            }
        }
    }

    #[test]
    fn a_request_that_core_stopped_by_itself_is_not_silent() {
        let mut talks = Talks::default();
        let (ticket, _) = join(&mut talks, "5f");
        let result = Err(CodeProblem::Stopped);
        talks.hear(Tell::Joined { ticket, result });
        assert_eq!(talks.joining, Joining::Failed(CodeProblem::Stopped));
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
        // A persistence error must not be reported as a verification mismatch.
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
        // A successful history read does not establish that writes have recovered.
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
            given: "Alpha".into(),
            bond: Bond::Friend,
            presence: Presence::Online,
            playing: None,
            status: String::new(),
            verified: false,
            typing: false,
            unread: 0,
            route: Route::Ready,
        }
    }

    fn with(bond: Bond) -> Talks {
        let mut talks = opened(0..1);
        talks.hear(Tell::Chats(vec![Chat { bond, ..friend() }]));
        talks
    }

    fn manages(ask: Option<Ask>, wanted: Management) -> Ticket {
        match ask {
            Some(Ask::Manage {
                chat: FRIEND,
                ticket,
                change,
            }) if change == wanted => ticket,
            _ => panic!("not asked, or for something else"),
        }
    }

    #[test]
    fn only_what_fits_the_friendship_can_be_changed() {
        let all = || [Rename("Bravo".into()), Remove, Block, Unblock];
        for (bond, fits) in [
            (Bond::Friend, [true, true, true, false]),
            (Bond::Removed, [false, false, true, false]),
            (Bond::Blocked, [false, false, false, true]),
        ] {
            for (change, fits) in all().into_iter().zip(fits) {
                assert_eq!(with(bond).manage(FRIEND, change).is_some(), fits);
            }
        }
        assert!(with(Bond::Friend).manage(ChatId(9), Remove).is_none());
    }

    #[test]
    fn a_nickname_is_trimmed_and_an_empty_one_brings_the_name_back() {
        let mut talks = with(Bond::Friend);
        for same in ["", "  ", "Alpha", " Alpha "] {
            assert!(talks.manage(FRIEND, Rename(same.into())).is_none());
        }
        manages(
            talks.manage(FRIEND, Rename(" Bravo\n".into())),
            Rename("Bravo".into()),
        );
        for back in ["", " Alpha "] {
            let mut talks = with(Bond::Friend);
            talks.chats[0].name = "Bravo".into();
            assert!(talks.manage(FRIEND, Rename("Bravo".into())).is_none());
            manages(
                talks.manage(FRIEND, Rename(back.into())),
                Rename(String::new()),
            );
        }
    }

    #[test]
    fn nothing_is_sent_behind_a_removal() {
        for change in [Remove, Block] {
            let mut talks = with(Bond::Friend);
            talks.talk(FRIEND).write("text".into());
            let ticket = manages(talks.manage(FRIEND, change.clone()), change.clone());
            assert!(talks.talk(FRIEND).parting());
            assert!(talks.submit(FRIEND).is_none());
            assert!(talks.manage(FRIEND, Remove).is_none(), "one at a time");
            let (chat, why) = (FRIEND, ManageProblem::Storage(Problem::DiskFull));
            let answer = |ticket, result| Tell::Managed {
                chat,
                ticket,
                result,
            };
            let old = talks.hear(answer(Ticket(0), Ok(())));
            assert_eq!(old, Change::default(), "an answer to something else");
            let failed = talks.hear(answer(ticket, Err(why)));
            assert_eq!(failed.unmanaged, Some(FRIEND));
            assert!(talks.talk(FRIEND).unmanaged == Some((change.clone(), why)));
            // A failed contact change leaves the friendship usable.
            manages(talks.manage(FRIEND, change.clone()), change);
            assert!(talks.talk(FRIEND).unmanaged.is_none());
            talks.lose_core();
            assert!(talks.submit(FRIEND).is_some());
        }
        // Renaming a contact must not block sends.
        let mut talks = with(Bond::Friend);
        assert!(talks.manage(FRIEND, Rename("Bravo".into())).is_some());
        submit(&mut talks, "text");
    }

    #[test]
    fn a_removed_friend_keeps_the_messages_and_the_unsent_text() {
        for bond in [Bond::Removed, Bond::Blocked] {
            let mut talks = with(Bond::Friend);
            let chat = FRIEND;
            let ticket = submit(&mut talks, "text");
            let why = Problem::NotConnected;
            talks.hear(Tell::Refused { chat, ticket, why });
            talks.hear(Tell::Comparison {
                chat,
                value: "ab".repeat(32),
            });
            assert!(talks.verify(chat, &"cd".repeat(32)).is_some());
            talks.hear(Tell::Chats(vec![Chat { bond, ..friend() }]));
            assert_eq!(talks.talk(chat).draft(), "text");
            assert_eq!(ids(&mut talks), [0]);
            // Clear state tied to the previous connection.
            assert_eq!(talks.talk(chat).trouble(), None);
            assert_eq!(talks.talk(chat).compared, Compared::Idle);
            assert!(talks.talk(chat).value.is_empty());
            assert!(talks.submit(chat).is_none() && talks.compare(chat).is_none());
            assert!(talks.search(chat, "text").is_some());
            talks.hear(Tell::Chats(vec![friend()]));
            assert!(talks.submit(chat).is_some() && talks.compare(chat).is_some());
        }
    }

    #[test]
    fn unsaved_text_is_known_before_the_program_ends() {
        let mut talks = opened(0..1);
        talks.hear(Tell::Chats(vec![friend()]));
        assert!(talks.unsaved().is_empty());
        talks.talk(FRIEND).write(" \n".into());
        assert!(talks.unsaved().is_empty());
        submit(&mut talks, "first");
        assert_eq!(talks.unsaved(), ["Alpha"], "core can still refuse it");
        let (ticket, ..) = kept(talks.keep_drafts(false));
        assert_eq!(talks.unsaved(), ["Alpha"]);
        answer_kept(&mut talks, ticket, Ok(()));
        assert!(talks.unsaved().is_empty(), "core has it, sent or not");
        put_in(&mut talks, 5..5, " and more");
        assert_eq!(talks.unsaved(), ["Alpha"]);
        put_in(&mut talks, 0..5, "last");
        assert_eq!(talks.unsaved(), ["Alpha"]);
        let mut talks = opened(0..1);
        talks.hear(Tell::Chats(vec![friend()]));
        submit(&mut talks, "first");
        talks.lose_core();
        assert_eq!(talks.unsaved(), ["Alpha"], "nobody saves it anymore");
        let mut talks = opened(0..1);
        talks.hear(Tell::Chats(vec![friend()]));
        let (chat, ticket) = (FRIEND, submit(&mut talks, "first"));
        talks.hear(Tell::Saved { chat, ticket });
        assert!(talks.unsaved().is_empty(), "it is a message now");
    }

    const PLAIN: Appearance = Appearance {
        dark: false,
        layout: Layout::List,
        compact: false,
        zoom: 100,
    };
    const DARK: Appearance = Appearance {
        dark: true,
        ..PLAIN
    };
    const LARGE: Appearance = Appearance { zoom: 150, ..DARK };

    fn looking(value: Appearance) -> Talks {
        let mut talks = Talks::default();
        assert!(talks.hear(Tell::Appearance(value)).look);
        talks.hear(Tell::Opened(Profile {
            id: ProfileId(1),
            name: "Me".into(),
        }));
        talks
    }

    fn saves(ask: Option<Ask>, wanted: Appearance) -> Ticket {
        match ask {
            Some(Ask::SetAppearance { ticket, value }) if value == wanted => ticket,
            _ => panic!("this look isn't being saved"),
        }
    }

    fn answer(talks: &mut Talks, ticket: Ticket, result: Result<(), ProfileProblem>) -> bool {
        talks.hear(Tell::AppearanceSaved { ticket, result }).look
    }

    #[test]
    fn the_look_of_a_profile_is_shown_and_not_saved_again() {
        let mut talks = looking(LARGE);
        assert!(talks.look.now == LARGE);
        assert!(talks.next_look().is_none() && talks.last_settings().is_empty());
        assert!(talks.choose_look(LARGE).is_none(), "nothing changed");
    }

    #[test]
    fn only_the_newest_of_several_quick_choices_is_saved() {
        let mut talks = looking(PLAIN);
        let first = saves(talks.choose_look(DARK), DARK);
        let compact = Appearance {
            compact: true,
            ..DARK
        };
        assert!(talks.choose_look(compact).is_none(), "one at a time");
        assert!(talks.choose_look(LARGE).is_none(), "one at a time");
        assert!(talks.look.now == LARGE, "a choice shows at once");
        assert!(answer(&mut talks, first, Ok(())));
        let second = saves(talks.next_look(), LARGE);
        assert!(talks.next_look().is_none(), "one at a time");
        assert!(answer(&mut talks, second, Ok(())));
        assert!(talks.next_look().is_none() && talks.look.now == LARGE);
        // Reverting to the pending selection requires no additional write.
        let third = saves(talks.choose_look(DARK), DARK);
        assert!(talks.choose_look(PLAIN).is_none() && talks.choose_look(DARK).is_none());
        answer(&mut talks, third, Ok(()));
        assert!(talks.next_look().is_none());
    }

    #[test]
    fn an_old_answer_about_the_look_changes_nothing() {
        let mut talks = looking(PLAIN);
        let old = saves(talks.choose_look(DARK), DARK);
        answer(&mut talks, old, Ok(()));
        let new = saves(talks.choose_look(LARGE), LARGE);
        assert!(!answer(&mut talks, old, Err(ProfileProblem::DiskFull)));
        assert!(talks.look.problem.is_none() && talks.look.now == LARGE);
        assert!(
            talks.next_look().is_none(),
            "the new one is still on its way"
        );
        assert!(answer(&mut talks, new, Ok(())));
    }

    #[test]
    fn a_look_that_is_not_saved_stays_and_can_be_saved_again() {
        let mut talks = looking(PLAIN);
        let failed = saves(talks.choose_look(DARK), DARK);
        answer(&mut talks, failed, Err(ProfileProblem::DiskFull));
        assert_eq!(talks.look.problem, Some(ProfileProblem::DiskFull));
        assert!(talks.look.now == DARK);
        assert!(talks.next_look().is_none(), "never again on its own");
        let again = saves(talks.choose_look(DARK), DARK);
        assert_eq!(talks.look.problem, None);
        // Ignore stale save results after the selection changes.
        assert!(talks.choose_look(LARGE).is_none());
        answer(&mut talks, again, Err(ProfileProblem::DiskFull));
        assert_eq!(talks.look.problem, None);
        let newest = saves(talks.next_look(), LARGE);
        answer(&mut talks, newest, Ok(()));
        assert_eq!(talks.look.problem, None);
        // Returning to the original appearance still requires a write after an intervening save.
        saves(talks.choose_look(PLAIN), PLAIN);
    }

    #[test]
    fn the_newest_look_is_handed_over_before_the_end() {
        let mut talks = looking(PLAIN);
        let first = saves(talks.choose_look(DARK), DARK);
        assert!(talks.last_settings().is_empty(), "it is on its way already");
        assert!(talks.choose_look(LARGE).is_none());
        let last = saves(talks.last_settings().pop(), LARGE);
        assert!(!answer(&mut talks, first, Ok(())));
        assert!(talks.next_look().is_none() && talks.last_settings().is_empty());
        assert!(answer(&mut talks, last, Ok(())));
    }

    #[test]
    fn without_a_profile_no_look_is_saved() {
        let mut talks = Talks::default();
        assert!(talks.choose_look(DARK).is_none() && talks.last_settings().is_empty());
        assert!(talks.look.now == DARK);
    }

    #[test]
    fn a_media_choice_that_is_not_saved_stays_and_can_be_saved_again() {
        use crate::link::Downloads;
        let submitted = |ask: Option<Ask>| match ask {
            Some(Ask::SetMedia { ticket, value }) => (ticket, value),
            _ => panic!("no media settings are being saved"),
        };
        let mut talks = looking(PLAIN);
        assert!(talks.hear(Tell::Media(MediaSettings::default())).media);
        assert!(talks.next_media().is_none() && talks.last_settings().is_empty());
        let images = MediaSettings {
            downloads: Downloads::Images,
            autoplay_gifs: true,
        };
        let (ticket, value) = submitted(talks.choose_media(images));
        assert!(value == images);
        let result = Err(ProfileProblem::DiskFull);
        assert!(talks.hear(Tell::MediaSaved { ticket, result }).media);
        assert!(talks.media.now == images && talks.media.problem.is_some());
        assert!(talks.next_media().is_none(), "never again on its own");
        let (ticket, _) = submitted(talks.choose_media(images));
        let quiet = MediaSettings {
            autoplay_gifs: false,
            ..images
        };
        assert!(talks.choose_media(quiet).is_none(), "one at a time");
        let last = submitted(talks.last_settings().pop());
        assert!(last.1 == quiet, "handed over before the end");
        let result = Ok(());
        assert!(!talks.hear(Tell::MediaSaved { ticket, result }).media);
        let (ticket, result) = (last.0, Ok(()));
        assert!(talks.hear(Tell::MediaSaved { ticket, result }).media);
        assert!(talks.media.problem.is_none());
    }

    fn saved_keys(ask: Option<Ask>) -> (Ticket, Vec<KeyEntry>) {
        match ask {
            Some(Ask::SetKeys { ticket, value }) => (ticket, value),
            _ => panic!("no shortcuts are being saved"),
        }
    }

    #[test]
    fn shortcuts_apply_at_once_and_are_saved_one_after_the_other() {
        let mut talks = looking(PLAIN);
        let newer = KeyEntry {
            action: 500,
            modifiers: 0,
            key: "F13".into(),
        };
        assert!(talks.hear(Tell::Keys(vec![newer.clone()])).keys);
        assert!(talks.next_keys().is_none() && talks.last_settings().is_empty());
        let mut keys = talks.keys.now.clone();
        keys.set(Action::Settings, None);
        let (first, value) = saved_keys(talks.choose_keys(keys.clone()));
        assert_eq!(value.len(), 2);
        assert_eq!(value[0], newer, "kept for a newer version");
        keys.set(Action::GlobalMute, Some(Chord::new(0, "F8")));
        assert!(talks.choose_keys(keys.clone()).is_none(), "one at a time");
        assert!(talks.keys.now == keys);
        let full = Err(ProfileProblem::DiskFull);
        let ticket = first;
        assert!(
            talks
                .hear(Tell::KeysSaved {
                    ticket,
                    result: full
                })
                .keys
        );
        assert_eq!(talks.keys.problem, None, "a newer choice follows");
        let (ticket, value) = saved_keys(talks.next_keys());
        assert_eq!(value.len(), 3);
        talks.hear(Tell::KeysSaved {
            ticket,
            result: full,
        });
        assert_eq!(talks.keys.problem, Some(ProfileProblem::DiskFull));
        assert!(talks.next_keys().is_none(), "never again on its own");
        let (ticket, _) = saved_keys(talks.choose_keys(keys.clone()));
        keys.reset();
        assert!(talks.choose_keys(keys).is_none());
        let (_, last) = saved_keys(talks.last_settings().pop());
        assert_eq!(last, [newer]);
        assert!(
            !talks
                .hear(Tell::KeysSaved {
                    ticket,
                    result: Ok(())
                })
                .keys
        );
    }

    #[test]
    fn both_settings_are_handed_over_before_the_end() {
        let mut talks = looking(PLAIN);
        saves(talks.choose_look(DARK), DARK);
        assert!(talks.choose_look(LARGE).is_none());
        let mut keys = Keys::default();
        keys.set(Action::Mute, None);
        saved_keys(talks.choose_keys(keys.clone()));
        keys.set(Action::Deafen, None);
        assert!(talks.choose_keys(keys).is_none());
        let mut asks = talks.last_settings();
        assert_eq!(saved_keys(asks.pop()).1.len(), 2);
        saves(asks.pop(), LARGE);
        assert!(asks.is_empty());
    }

    fn with_status(value: &str) -> Talks {
        let mut talks = looking(PLAIN);
        assert!(talks.hear(Tell::Status(value.into())).status);
        assert!(!talks.status.can_save());
        talks
    }

    fn submits(ask: Option<Ask>, wanted: &str) -> Ticket {
        match ask {
            Some(Ask::SetStatus { ticket, value }) if value == wanted => ticket,
            _ => panic!("expected a status save command"),
        }
    }

    fn settle(talks: &mut Talks, ticket: Ticket, result: Result<&str, StatusProblem>) -> bool {
        let result = result.map(str::to_owned);
        talks.hear(Tell::StatusSaved { ticket, result }).status
    }

    #[test]
    fn a_status_is_trimmed_saved_once_and_cleared_with_an_empty_text() {
        let mut talks = with_status("Away");
        assert!(talks.save_status().is_none(), "nothing changed");
        // Two lines copied on Windows.
        talks.status.write("  Back\r at nine ");
        let ticket = submits(talks.save_status(), "Back at nine");
        assert!(!talks.status.can_save() && talks.save_status().is_none());
        assert!(settle(&mut talks, ticket, Ok("Back at nine")));
        assert_eq!(talks.status.text, "Back at nine");
        assert!(!talks.status.can_save());
        assert!(!settle(&mut talks, ticket, Ok("Away")), "answered already");
        talks.status.write("   ");
        let ticket = submits(talks.save_status(), "");
        settle(&mut talks, ticket, Ok(""));
        assert!(talks.status.text.is_empty() && !talks.status.can_save());
        // Surrounding spaces alone are no change.
        talks.status.write(" ");
        assert!(talks.save_status().is_none() && talks.status.text.is_empty());
    }

    #[test]
    fn text_typed_during_a_save_stays_and_can_be_saved_next() {
        let mut talks = with_status("");
        talks.status.write("One");
        let first = submits(talks.save_status(), "One");
        talks.status.write("One more");
        assert!(talks.save_status().is_none(), "one at a time");
        settle(&mut talks, first, Ok("One"));
        assert_eq!(talks.status.text, "One more");
        submits(talks.save_status(), "One more");
    }

    #[test]
    fn a_status_that_is_not_saved_stays_in_the_editor() {
        let full = StatusProblem::Storage(ProfileProblem::DiskFull);
        let mut talks = with_status("Away");
        talks.status.write("Back");
        let failed = submits(talks.save_status(), "Back");
        assert!(settle(&mut talks, failed, Err(full)));
        assert_eq!(talks.status.problem, Some(full));
        assert_eq!(talks.status.text, "Back");
        let again = submits(talks.save_status(), "Back");
        assert_eq!(talks.status.problem, None);
        settle(&mut talks, again, Ok("Back"));
        assert!(!talks.status.can_save());
    }

    #[test]
    fn a_previous_status_can_be_reapplied_after_an_uncertain_save() {
        let mut talks = with_status("Away");
        talks.status.write("Back");
        let attempt = submits(talks.save_status(), "Back");
        settle(
            &mut talks,
            attempt,
            Err(StatusProblem::Storage(ProfileProblem::DiskFull)),
        );
        talks.status.write("Away");
        let retry = submits(talks.save_status(), "Away");
        settle(&mut talks, retry, Ok("Away"));
        assert!(!talks.status.can_save());
    }

    #[test]
    fn an_invalid_status_is_explained_without_asking_the_worker() {
        let mut talks = with_status("");
        for wrong in ["a".repeat(129), "a\u{202e}b".into(), "a\tb".into()] {
            talks.status.write(&wrong);
            assert!(talks.save_status().is_none());
            assert_eq!(talks.status.problem, Some(StatusProblem::Invalid));
            assert_eq!(talks.status.text, wrong);
            talks.status.write("a");
            assert_eq!(talks.status.problem, None, "the text changed");
        }
        // An emoji that joins two characters is valid.
        let emoji = "\u{1f9d1}\u{200d}\u{1f4bb}";
        talks.status.write(emoji);
        submits(talks.save_status(), emoji);
        talks.lose_core();
        assert_eq!(talks.status.text, emoji);
    }

    #[test]
    fn without_a_profile_no_status_is_saved() {
        let mut talks = Talks::default();
        talks.status.write("Away");
        assert!(talks.save_status().is_none());
    }

    fn looks_for(ask: Option<Ask>, wanted: &str) -> Ticket {
        match ask {
            Some(Ask::Search { chat, ticket, text }) if text == wanted => {
                assert_eq!(chat, FRIEND);
                ticket
            }
            _ => panic!("core isn't asked for this text"),
        }
    }

    fn finds(talks: &mut Talks, ticket: Ticket, ids: &[u64]) -> bool {
        let rows = ids.iter().map(|id| row(*id, Delivery::Delivered));
        let tell = Tell::Found {
            chat: FRIEND,
            ticket,
            rows: rows.collect(),
            more: false,
            incomplete: false,
        };
        talks.hear(tell).search
    }

    #[test]
    fn only_the_newest_search_counts() {
        let mut talks = Talks::default();
        let first = looks_for(talks.search(FRIEND, " go "), "go");
        assert!(talks.search(FRIEND, "go").is_none(), "the same text");
        let second = looks_for(talks.search(FRIEND, "good"), "good");
        assert!(!finds(&mut talks, first, &[1]));
        assert_eq!(talks.search.state, Finding::Waiting);
        assert!(finds(&mut talks, second, &[3, 2]));
        assert_eq!(talks.search.state, Finding::Done);
        assert_eq!(talks.search.rows.len(), 2);
        assert!(!finds(&mut talks, second, &[]), "answered already");
        // Clear prior results immediately when the query changes.
        let third = looks_for(talks.search(FRIEND, "good g"), "good g");
        assert!(talks.search.rows.is_empty());
        assert!(finds(&mut talks, third, &[]) && talks.search.rows.is_empty());
    }

    #[test]
    fn a_search_that_is_over_is_ended_once() {
        let mut talks = Talks::default();
        assert!(talks.search(FRIEND, "  ").is_none() && talks.end_search().is_none());
        let running = looks_for(talks.search(FRIEND, "go"), "go");
        assert_ne!(looks_for(talks.search(FRIEND, " "), ""), running);
        assert!(!finds(&mut talks, running, &[1]) && talks.search.rows.is_empty());
        assert_eq!(talks.search.state, Finding::Idle);
        let done = looks_for(talks.search(FRIEND, "go"), "go");
        finds(&mut talks, done, &[1]);
        assert!(talks.end_search().is_none(), "core isn't looking anymore");
        assert!(talks.search.rows.is_empty());
    }

    #[test]
    fn results_of_one_chat_never_show_in_another() {
        let mut talks = Talks::default();
        let first = looks_for(talks.search(FRIEND, "go"), "go");
        finds(&mut talks, first, &[1]);
        let other = ChatId(2);
        let ask = talks.search(other, "go");
        assert!(matches!(ask, Some(Ask::Search { chat, .. }) if chat == other));
        assert!(talks.search.rows.is_empty() && talks.search.chat == Some(other));
        // A matching ticket alone cannot authorize results for another chat.
        let ticket = talks.search.ticket.unwrap();
        assert!(!finds(&mut talks, ticket, &[1]) && talks.search.rows.is_empty());
        let (chat, why) = (FRIEND, Problem::StorageBusy);
        assert!(!talks.hear(Tell::NotSearched { chat, ticket, why }).search);
        assert_eq!(talks.search.state, Finding::Waiting);
        let (chat, rows, more) = (other, vec![row(4, Delivery::Delivered)], false);
        let tell = Tell::Found {
            chat,
            ticket,
            rows,
            more,
            incomplete: true,
        };
        assert!(talks.hear(tell).search && talks.search.rows.len() == 1);
        assert!(talks.search.incomplete);
        // An incomplete result must not affect the next query.
        looks_for(talks.search(FRIEND, "go"), "go");
        assert!(!talks.search.incomplete);
    }

    #[test]
    fn a_search_can_be_too_long_or_fail() {
        let mut talks = Talks::default();
        let longest = "é".repeat(crate::link::MAX_QUERY_CHARS);
        let running = looks_for(talks.search(FRIEND, &longest), &longest);
        // Crossing the query limit cancels the active search without submitting the oversized text.
        looks_for(talks.search(FRIEND, &format!("{longest}é")), "");
        assert_eq!(talks.search.state, Finding::TooLong);
        assert!(!finds(&mut talks, running, &[1]));
        let failed = looks_for(talks.search(FRIEND, "go"), "go");
        let fail = |ticket| Tell::NotSearched {
            chat: FRIEND,
            ticket,
            why: Problem::StorageBusy,
        };
        assert!(!talks.hear(fail(running)).search);
        assert!(talks.hear(fail(failed)).search);
        assert_eq!(talks.search.state, Finding::Failed(Problem::StorageBusy));
        assert_ne!(looks_for(talks.search(FRIEND, "go"), "go"), failed);
    }

    fn kept(mut asks: Vec<Ask>) -> (Ticket, String, Option<String>) {
        assert_eq!(asks.len(), 1);
        match asks.pop() {
            Some(Ask::KeepDraft {
                chat,
                ticket,
                text,
                sending,
            }) => {
                assert_eq!(chat, FRIEND);
                (ticket, text, sending.map(|s| s.rest))
            }
            _ => panic!("another order"),
        }
    }

    fn answer_kept(talks: &mut Talks, ticket: Ticket, result: Result<(), Problem>) -> bool {
        let chat = FRIEND;
        let tell = Tell::DraftKept {
            chat,
            ticket,
            result,
        };
        talks.hear(tell).kept == Some(FRIEND)
    }

    #[test]
    fn a_draft_is_kept_once_and_one_at_a_time() {
        let mut talks = opened(0..1);
        talks.hear(Tell::Chats(vec![friend()]));
        assert!(talks.keep_drafts(false).is_empty());
        put_in(&mut talks, 0..0, "go");
        let (first, text, rest) = kept(talks.keep_drafts(false));
        assert_eq!((text.as_str(), rest), ("go", None));
        assert!(talks.keep_drafts(false).is_empty(), "core has this text");
        assert!(talks.keep_next(FRIEND).is_none());
        assert_eq!(talks.unsaved(), ["Alpha"], "not until core says so");
        put_in(&mut talks, 2..2, "od");
        assert!(talks.keep_drafts(false).is_empty() && talks.keeping());
        assert!(answer_kept(&mut talks, first, Ok(())));
        assert!(!answer_kept(&mut talks, first, Ok(())), "answered already");
        let (second, text, _) = kept(talks.keep_next(FRIEND).into_iter().collect());
        assert_eq!(text, "good");
        // Queue the final draft even when a previous save is pending.
        put_in(&mut talks, 4..4, " game");
        let (third, text, _) = kept(talks.keep_drafts(true));
        assert_eq!(text, "good game");
        assert!(!answer_kept(&mut talks, second, Ok(())));
        assert!(answer_kept(&mut talks, third, Ok(())) && !talks.keeping());
        assert!(talks.unsaved().is_empty() && talks.keep_drafts(true).is_empty());
        // Whitespace-only drafts are equivalent to an empty editor.
        put_in(&mut talks, 0..9, "\n ");
        assert_eq!(kept(talks.keep_drafts(false)).1, "");
    }

    #[test]
    fn a_short_text_that_is_sent_at_once_is_never_kept() {
        let (mut talks, chat) = (opened(0..1), FRIEND);
        let ticket = submit(&mut talks, "go");
        talks.hear(Tell::Saved { chat, ticket });
        assert!(talks.keep_drafts(false).is_empty() && talks.keep_drafts(true).is_empty());
    }

    #[test]
    fn a_draft_that_could_not_be_kept_is_said_and_tried_again() {
        let mut talks = opened(0..1);
        talks.hear(Tell::Chats(vec![friend()]));
        put_in(&mut talks, 0..0, "go");
        let (ticket, ..) = kept(talks.keep_drafts(false));
        let why = Problem::StorageBusy;
        assert!(answer_kept(&mut talks, ticket, Err(why)));
        assert_eq!(talks.talk(FRIEND).trouble(), Some(Trouble::Keeping(why)));
        assert!(talks.keep_next(FRIEND).is_none(), "not over and over");
        assert_eq!(talks.unsaved(), ["Alpha"]);
        let (ticket, text, _) = kept(talks.keep_drafts(false));
        assert_eq!(text, "go");
        answer_kept(&mut talks, ticket, Ok(()));
        assert_eq!(talks.talk(FRIEND).trouble(), None);
        assert!(talks.unsaved().is_empty());
    }

    #[test]
    fn the_draft_of_the_last_time_is_there_before_the_chats() {
        let (mut talks, chat) = (Talks::default(), FRIEND);
        let text = " Go\n  now".to_owned();
        talks.hear(Tell::Draft { chat, text });
        talks.hear(Tell::Chats(vec![friend()]));
        assert_eq!(talks.talk(FRIEND).draft(), " Go\n  now");
        assert!(talks.keep_drafts(false).is_empty() && talks.unsaved().is_empty());
        talks.talk(FRIEND).write(String::new());
        assert_eq!(kept(talks.keep_drafts(false)).1, "", "it goes there too");
    }

    #[test]
    fn a_draft_that_can_not_be_read_stays_until_there_is_a_new_one() {
        let (mut talks, chat) = (Talks::default(), FRIEND);
        let why = Problem::DamagedRecord;
        talks.hear(Tell::DraftUnavailable { chat, why });
        assert_eq!(talks.talk(FRIEND).trouble(), Some(Trouble::Lost(why)));
        assert!(talks.keep_drafts(true).is_empty());
        put_in(&mut talks, 0..0, "go");
        let (ticket, ..) = kept(talks.keep_drafts(false));
        assert_eq!(talks.talk(FRIEND).trouble(), Some(Trouble::Lost(why)));
        answer_kept(&mut talks, ticket, Ok(()));
        assert_eq!(talks.talk(FRIEND).trouble(), None);
    }

    /// Model FIFO draft writes independently of when the UI receives their acknowledgments.
    #[derive(Default)]
    struct Core {
        draft: String,
        saves: bool,
        sent: Option<Ticket>,
        tells: std::collections::VecDeque<Tell>,
    }

    impl Core {
        fn take(&mut self, asks: impl IntoIterator<Item = Ask>) {
            for ask in asks {
                let tell = match ask {
                    Ask::Send { chat, ticket, .. } if self.saves => {
                        self.draft.clear();
                        self.sent = Some(ticket);
                        Tell::Saved { chat, ticket }
                    }
                    Ask::Send { chat, ticket, .. } => {
                        let why = Problem::NotConnected;
                        Tell::Refused { chat, ticket, why }
                    }
                    Ask::KeepDraft {
                        chat,
                        ticket,
                        text,
                        sending,
                    } => {
                        let sent = sending.filter(|s| self.sent == Some(s.ticket));
                        self.draft = sent.map_or(text, |s| s.rest);
                        let result = Ok(());
                        Tell::DraftKept {
                            chat,
                            ticket,
                            result,
                        }
                    }
                    _ => panic!("another order"),
                };
                self.tells.push_back(tell);
            }
        }

        /// Deliver up to `count` queued acknowledgments and process the resulting UI commands.
        fn answer(&mut self, talks: &mut Talks, count: usize) {
            for _ in 0..count {
                let Some(tell) = self.tells.pop_front() else {
                    return;
                };
                let next = talks.hear(tell).kept.and_then(|c| talks.keep_next(c));
                self.take(next);
            }
        }
    }

    /// Vary the order of edits, sends, saves, delayed responses and shutdown.
    /// Reopening must preserve unsent edits without restoring committed text.
    #[test]
    fn a_restart_brings_back_exactly_what_was_not_sent() {
        let mut runs = 0;
        // Each bit selects an optional step in the sequence.
        for case in 0..32_u32 {
            let does = |bit: u32| case & (1 << bit) != 0;
            for heard in 0..36 {
                let mut talks = opened(0..1);
                let mut core = Core {
                    saves: does(0),
                    ..Core::default()
                };
                put_in(&mut talks, 0..0, "go");
                if does(1) {
                    core.take(talks.keep_drafts(false));
                }
                core.answer(&mut talks, heard % 3);
                core.take(talks.submit(FRIEND));
                if does(2) {
                    put_in(&mut talks, 2..2, " on");
                }
                if does(3) {
                    core.take(talks.keep_drafts(false));
                }
                core.answer(&mut talks, heard / 3 % 4);
                if does(4) {
                    let end = talks.talk(FRIEND).draft().len();
                    put_in(&mut talks, end..end, "!");
                    core.take(talks.keep_drafts(false));
                }
                core.answer(&mut talks, heard / 12);
                core.take(talks.keep_drafts(true));
                let on = if does(2) { " on" } else { "" };
                let end = if does(4) { "!" } else { "" };
                let sent = if core.saves { "" } else { "go" };
                assert_eq!(core.draft, format!("{sent}{on}{end}"), "{case} {heard}");
                runs += 1;
            }
        }
        assert_eq!(runs, 32 * 36);
    }

    const OTHER: ChatId = ChatId(2);

    fn someone(id: ChatId, bond: Bond) -> Chat {
        Chat {
            id,
            bond,
            ..friend()
        }
    }

    fn two_friends() -> Talks {
        let mut talks = Talks::default();
        let chats = [FRIEND, OTHER].map(|id| someone(id, Bond::Friend));
        talks.hear(Tell::Chats(chats.into()));
        talks
    }

    fn offer(talks: &mut Talks, chat: ChatId, id: u64) -> OfferId {
        let offer = OfferId(id);
        let name = FileName::new("notes.txt").unwrap();
        let size = 5;
        let change = talks.hear(Tell::FileOffer {
            chat,
            offer,
            name,
            size,
        });
        assert!(change.offers && change.talk == Some(chat));
        offer
    }

    #[test]
    fn a_file_waits_above_the_writing_box_of_its_own_chat() {
        let mut talks = two_friends();
        assert!(!talks.attach(ChatId(3), "/a/notes.txt".into()));
        assert!(talks.attach(FRIEND, "/a/notes.txt".into()));
        assert!(talks.submit_file(OTHER).is_none());
        assert!(talks.submit_file(FRIEND).is_none());
        talks.measured(FRIEND, Path::new("/a/notes.txt"), Ok(1));
        let Some(Ask::SendFile { chat, ticket, path }) = talks.submit_file(FRIEND) else {
            panic!("not sent");
        };
        assert!(chat == FRIEND && path == Path::new("/a/notes.txt"));
        // Keep the pending attachment visible and prevent replacement or duplicate submission.
        assert!(talks.submit_file(FRIEND).is_none());
        assert!(!talks.attach(FRIEND, "/b/other.txt".into()));
        talks.detach(FRIEND);
        assert!(talks.talk(FRIEND).parcel.is_some());
        // Ignore a response for a different ticket.
        let late = Ticket(ticket.0 + 1);
        assert_eq!(
            talks.hear(Tell::FileSent { chat, ticket: late }),
            Change::default()
        );
        let why = FileProblem::Busy;
        talks.hear(Tell::FileRefused {
            chat,
            ticket: late,
            why,
        });
        let parcel = talks.talk(chat).parcel.as_ref().unwrap();
        assert!(parcel.sending() && parcel.problem.is_none());
        talks.hear(Tell::FileRefused { chat, ticket, why });
        let parcel = talks.talk(chat).parcel.as_ref().unwrap();
        assert!(parcel.problem == Some(why) && parcel.ready() && !parcel.wrong());
        let Some(Ask::SendFile { ticket: next, .. }) = talks.submit_file(FRIEND) else {
            panic!("not sent again");
        };
        assert!(next != ticket);
        assert!(!talks.hear(Tell::FileSent { chat, ticket }).sent);
        assert!(talks.hear(Tell::FileSent { chat, ticket: next }).sent);
        assert!(talks.talk(chat).parcel.is_none());
    }

    #[test]
    fn a_file_that_can_never_be_sent_stays_with_its_reason() {
        let mut talks = two_friends();
        for path in ["/a/CON", "/a/..", "/"] {
            assert!(talks.attach(FRIEND, path.into()));
            talks.measured(FRIEND, Path::new(path), Ok(1));
            let problem = talks.talk(FRIEND).parcel.as_ref().unwrap().problem;
            assert_eq!(problem, Some(FileProblem::InvalidName), "{path}");
            assert!(talks.submit_file(FRIEND).is_none());
        }
        for why in [FileProblem::TooLarge, FileProblem::NotAFile] {
            assert!(talks.attach(FRIEND, "/a/b.txt".into()));
            // Ignore metadata for a replaced attachment.
            talks.measured(FRIEND, Path::new("/"), Err(why));
            let pending = talks.talk(FRIEND).parcel.as_ref().unwrap();
            assert!(pending.size.is_none() && pending.problem.is_none());
            assert!(!pending.ready());
            talks.measured(FRIEND, Path::new("/a/b.txt"), Err(why));
            assert!(talks.submit_file(FRIEND).is_none());
        }
        talks.detach(FRIEND);
        assert!(talks.talk(FRIEND).parcel.is_none());
    }

    #[test]
    fn only_the_open_offer_of_the_same_chat_can_be_answered() {
        let mut talks = two_friends();
        let first = offer(&mut talks, FRIEND, 1);
        let save = || FileAnswer::Save("/folder".into());
        assert!(talks.answer_file(OTHER, first, save()).is_none());
        // A different offer arrived while the folder picker was open.
        talks.hear(Tell::FileGone {
            chat: FRIEND,
            offer: first,
        });
        assert!(talks.answer_file(FRIEND, first, save()).is_none());
        let second = offer(&mut talks, FRIEND, 2);
        assert!(talks.answer_file(FRIEND, first, save()).is_none());
        talks.no_folder(FRIEND, first);
        talks.hear(Tell::FileNotSaved {
            chat: FRIEND,
            offer: first,
            why: FileProblem::Full,
        });
        talks.hear(Tell::FileGone {
            chat: FRIEND,
            offer: first,
        });
        assert!(talks.talk(FRIEND).offer.as_ref().unwrap().problem.is_none());
        let ask = talks.answer_file(FRIEND, second, save());
        assert!(
            matches!(ask, Some(Ask::AnswerFile { chat, offer, .. }) if chat == FRIEND && offer == second)
        );
        // Allow another response only after a failed destination selection.
        assert!(
            talks
                .answer_file(FRIEND, second, FileAnswer::Decline)
                .is_none()
        );
        let why = FileProblem::Folder;
        talks.hear(Tell::FileNotSaved {
            chat: FRIEND,
            offer: second,
            why,
        });
        assert_eq!(
            talks.talk(FRIEND).offer.as_ref().unwrap().problem,
            Some(why)
        );
        assert!(talks.answer_file(FRIEND, second, save()).is_some());
        assert!(talks.talk(FRIEND).offer.as_ref().unwrap().problem.is_none());
    }

    #[test]
    fn an_offer_is_news_until_it_was_on_the_screen() {
        let mut talks = two_friends();
        assert!(!talks.see_offer(FRIEND));
        offer(&mut talks, FRIEND, 1);
        assert!(talks.has_new_offer(FRIEND) && !talks.has_new_offer(OTHER));
        assert!(talks.see_offer(FRIEND) && !talks.see_offer(FRIEND));
        assert!(!talks.has_new_offer(FRIEND));
        offer(&mut talks, FRIEND, 2);
        assert!(talks.has_new_offer(FRIEND));
    }

    #[test]
    fn files_end_with_the_friendship_and_with_core() {
        for bond in [Bond::Removed, Bond::Blocked] {
            let mut talks = two_friends();
            talks.attach(FRIEND, "/a/notes.txt".into());
            talks.attach(OTHER, "/a/notes.txt".into());
            talks.measured(OTHER, Path::new("/a/notes.txt"), Ok(1));
            offer(&mut talks, FRIEND, 1);
            let chats = vec![someone(FRIEND, bond), someone(OTHER, Bond::Friend)];
            talks.hear(Tell::Chats(chats));
            let talk = talks.talk(FRIEND);
            assert!(talk.parcel.is_none() && talk.offer.is_none());
            assert!(!talks.attach(FRIEND, "/a/notes.txt".into()));
            assert!(talks.submit_file(OTHER).is_some());
            offer(&mut talks, OTHER, 2);
            talks.lose_core();
            let talk = talks.talk(OTHER);
            assert!(talk.offer.is_none());
            assert!(talk.parcel.as_ref().is_some_and(|p| !p.sending()));
        }
        // A pending removal prevents additional submissions.
        let mut talks = two_friends();
        talks.attach(FRIEND, "/a/notes.txt".into());
        talks.measured(FRIEND, Path::new("/a/notes.txt"), Ok(1));
        assert!(talks.manage(FRIEND, Block).is_some());
        assert!(talks.submit_file(FRIEND).is_none());
        assert!(!talks.attach(FRIEND, "/b.txt".into()));
    }

    #[test]
    fn opening_a_chat_again_keeps_why_a_file_ended_like_that() {
        let why = Some(FileProblem::Full);
        let saved = || FileState::Saved(Some("notes (2).txt".into()));
        for (known, loaded, kept) in [
            (saved(), FileState::Saved(None), saved()),
            (
                FileState::Stopped(why),
                FileState::Stopped(None),
                FileState::Stopped(why),
            ),
            (
                FileState::Unconfirmed(why),
                FileState::Unconfirmed(None),
                FileState::Unconfirmed(why),
            ),
            // Terminal transfer status takes precedence over delayed progress events.
            (
                FileState::Finishing,
                FileState::Saved(None),
                FileState::Saved(None),
            ),
            (
                FileState::Unconfirmed(why),
                FileState::Saved(None),
                FileState::Saved(None),
            ),
        ] {
            let mut talks = opened(0..1);
            let row = |state| Row {
                id: RowId(5),
                at: None,
                body: Body::File {
                    mine: false,
                    name: FileName::new("notes.txt").unwrap(),
                    size: 5,
                    state,
                },
            };
            let chat = FRIEND;
            talks.hear(Tell::Row {
                chat,
                row: row(known),
            });
            talks.hear(Tell::Page {
                chat,
                rows: vec![row(loaded)],
                older: false,
                more: false,
            });
            assert!(talks.talk(FRIEND).rows.last() == Some(&row(kept)));
        }
    }

    #[test]
    fn a_call_needs_a_friend_who_is_there() {
        let friend = |bond, presence| Chat {
            id: FRIEND,
            name: "Mika".into(),
            given: "Mika".into(),
            bond,
            presence,
            playing: None,
            status: String::new(),
            verified: false,
            typing: false,
            unread: 0,
            route: Route::Ready,
        };
        let there = |bond, presence| Tell::Chats(vec![friend(bond, presence)]);
        let mut talks = Talks::default();
        talks.hear(there(Bond::Friend, Presence::Online));
        assert!(talks.call(FRIEND).is_none(), "I'm offline");
        talks.hear(Tell::Connection(Connection::Online));
        assert!(talks.call(ChatId(2)).is_none(), "nobody");
        for (bond, presence) in [
            (Bond::Friend, Presence::Offline),
            (Bond::Friend, Presence::Reconnecting),
            (Bond::Removed, Presence::Online),
            (Bond::Blocked, Presence::Online),
        ] {
            talks.hear(there(bond, presence));
            assert!(talks.call(FRIEND).is_none(), "{bond:?} {presence:?}");
        }
        talks.hear(there(Bond::Friend, Presence::Online));
        assert!(talks.manage(FRIEND, Block).is_some());
        assert!(talks.call(FRIEND).is_none(), "about to be blocked");
        talks.talk(FRIEND).managing = None;
        let Some(Ask::Call { chat, ticket }) = talks.call(FRIEND) else {
            panic!("they are there")
        };
        assert_eq!(chat, FRIEND);
        assert!(talks.call(FRIEND).is_none(), "one at a time");
        let (call, why) = (CallId::Mine(ticket), CallEnd::NoAnswer);
        assert!(talks.hear(Tell::CallEnded { call, why }).call);
        assert!(!talks.hear(Tell::CallEnded { call, why }).call);
        // Call IDs distinguish repeated attempts with the same peer.
        assert!(
            matches!(talks.call(FRIEND), Some(Ask::Call { ticket: next, .. }) if next != ticket)
        );
        talks.lose_core();
        assert_eq!(talks.calls.now, None);
        // An unresolved device shutdown disables further calls.
        talks.hear(Tell::Connection(Connection::Online));
        let Some(Ask::Call { ticket, .. }) = talks.call(FRIEND) else {
            panic!("they are there")
        };
        let call = CallId::Mine(ticket);
        let (mic, speaker) = (Device::Stuck, Device::Off);
        assert!(talks.hear(Tell::Sound { call, mic, speaker }).call);
        assert!(!talks.hear(Tell::Sound { call, mic, speaker }).call);
        let why = CallEnd::DeviceStuck;
        assert!(talks.hear(Tell::CallEnded { call, why }).call);
        assert!(!talks.can_call(FRIEND) && talks.call(FRIEND).is_none());
        talks.lose_core();
        assert!(talks.calls.now.is_some_and(|c| c.stuck()));
    }

    fn person(id: u64, name: &str, state: Resume) -> Unfinished {
        let name = name.into();
        Unfinished { id, name, state }
    }

    fn online(people: &[Unfinished]) -> Talks {
        let mut talks = Talks::default();
        talks.hear(Tell::Connection(Connection::Online));
        assert!(talks.hear(Tell::Unfinished(None, people.to_vec())).invite);
        talks
    }

    fn resuming(talks: &Talks) -> Vec<bool> {
        let people = talks.unfinished.iter();
        people.map(|p| talks.is_resuming(p)).collect()
    }

    #[test]
    fn a_retry_sends_the_action_number_once() {
        for state in [
            Resume::Ready(70),
            Resume::Failed(70),
            Resume::Unavailable(70),
            Resume::ClockBehind(70),
        ] {
            // An action number can equal the row ID of another contact.
            let people = [
                person(1, "Alpha", state),
                person(70, "Bravo", Resume::Ready(1)),
            ];
            let mut talks = online(&people);
            assert_eq!(resuming(&talks), [false, false]);
            assert!(talks.resume(2).is_none(), "unknown");
            assert!(talks.resume(1) == Some(Ask::ResumePairing(70)));
            assert!(talks.resume(1).is_none(), "already sent");
            assert_eq!(resuming(&talks), [true, false]);
            assert!(talks.resume(70) == Some(Ask::ResumePairing(1)));
            // Unrelated events must not release the number.
            talks.hear(Tell::Chats(vec![friend()]));
            assert!(talks.resume(1).is_none());
        }
    }

    #[test]
    fn a_report_releases_only_the_retry_it_answers() {
        let people = [
            person(1, "Alpha", Resume::Failed(10)),
            person(2, "Bravo", Resume::Failed(20)),
        ];
        let mut talks = online(&people);
        assert!(talks.resume(1).is_some() && talks.resume(2).is_some());
        talks.hear(Tell::Unfinished(None, people.to_vec()));
        assert_eq!(resuming(&talks), [true, true]);
        // The worker can decline a retry without changing its number.
        talks.hear(Tell::Unfinished(Some(10), people.to_vec()));
        assert_eq!(resuming(&talks), [false, true]);
        assert!(talks.resume(1) == Some(Ask::ResumePairing(10)));
        assert!(talks.resume(2).is_none());
    }

    #[test]
    fn a_report_replaces_the_whole_list() {
        let mut talks = online(&[
            person(1, "Alpha", Resume::Ready(10)),
            person(2, "Alpha", Resume::Ready(11)),
        ]);
        assert!(talks.resume(1).is_some());
        let report = |state| Tell::Unfinished(None, vec![person(1, "Alpha", state)]);
        talks.hear(report(Resume::Trying));
        assert_eq!(resuming(&talks), [true]);
        assert!(talks.resume(1).is_none() && talks.resume(2).is_none());
        talks.hear(report(Resume::Failed(12)));
        assert_eq!(resuming(&talks), [false]);
        assert!(talks.resume(1) == Some(Ask::ResumePairing(12)));
        // An omitted row is no proof of a friendship. Only the chat list is.
        let change = talks.hear(Tell::Unfinished(None, Vec::new()));
        assert!(talks.unfinished.is_empty());
        let only = Change {
            invite: true,
            ..Change::default()
        };
        assert_eq!(change, only);
    }

    #[test]
    fn retries_need_a_connection() {
        for lost in [false, true] {
            let mut talks = online(&[
                person(1, "Alpha", Resume::Trying),
                person(2, "Bravo", Resume::Ready(10)),
                person(3, "Charlie", Resume::Ready(11)),
            ]);
            assert!(talks.resume(2).is_some());
            assert_eq!(resuming(&talks), [true, true, false]);
            if lost {
                talks.lose_core();
            } else {
                assert!(talks.hear(Tell::Connection(Connection::Offline)).invite);
            }
            assert_eq!(resuming(&talks), [false; 3]);
            assert!((1..=3).all(|id| talks.resume(id).is_none()));
        }
        let mut talks = Talks::default();
        assert!(!talks.hear(Tell::Connection(Connection::Offline)).invite);
    }

    #[test]
    fn a_pending_contact_has_no_chat_or_permissions() {
        let mut talks = online(&[person(FRIEND.0, "Alpha", Resume::Ready(10))]);
        assert!(talks.chats.is_empty() && talks.chat(FRIEND).is_none());
        assert!(talks.manage(FRIEND, Block).is_none());
        assert!(talks.compare(FRIEND).is_none());
        assert!(!talks.attach(FRIEND, "/a/notes.txt".into()));
        assert!(!talks.can_call(FRIEND));
        // A chat with the same name does not complete the pending contact.
        assert!(talks.hear(Tell::Chats(vec![friend()])).invite);
        assert_eq!(talks.unfinished.len(), 1);
    }

    #[test]
    fn a_pending_result_leaves_the_explanation_to_its_row() {
        let mut talks = online(&[]);
        let Some(Ask::Join { ticket, .. }) = talks.join("code") else {
            panic!("a code was entered")
        };
        let result = Err(CodeProblem::Pending);
        let change = talks.hear(Tell::Joined { ticket, result });
        assert!(change.invite && change.joined.is_none());
        assert_eq!(talks.joining, Joining::Idle);
        let request = asking(1, "Alpha");
        talks.hear(Tell::Requests(vec![request.clone()]));
        assert!(talks.answer(request.id, true).is_some());
        talks.hear(Tell::Requests(vec![]));
        let change = talks.hear(Tell::Answered {
            request: request.id,
            how: Answered::Pending,
        });
        assert!(change.invite && change.joined.is_none());
        assert_eq!(talks.unmade, Some((request, Answered::Pending)));
    }
}
