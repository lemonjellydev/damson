//! What the window and the messaging core say to each other. No toolkit types, and no peer or
//! message IDs: chats, messages and requests are named by numbers that mean nothing outside the
//! running program.
//!
//! Types that hold message texts, invitation codes or comparison values have no `Debug`, so none of
//! them ends up in an error message or a log by accident.

pub use damson_core::file::FileName;

/// A live offer, scoped to this process. It cannot authorize another request.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct OfferId(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileProblem {
    NotConnected,
    Busy,
    NotAFile,
    Elsewhere,
    InvalidName,
    TooLarge,
    Read,
    Folder,
    Full,
    Write,
    Leftover,
    History,
}

#[derive(Clone, Eq, PartialEq)]
pub enum FileAnswer {
    Save(std::path::PathBuf),
    Decline,
}

#[derive(Clone, Eq, PartialEq)]
pub enum FileState {
    Waiting,
    /// Bytes written on the receiving side.
    Transferring(u64),
    /// No cancellation once the sender has sent the end marker.
    Finishing,
    /// The new local name if a collision required a numbered copy.
    Saved(Option<String>),
    Stopped(Option<FileProblem>),
    Unconfirmed(Option<FileProblem>),
}

/// Names a profile on this computer.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ProfileId(pub u64);

/// Names a conversation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ChatId(pub u64);

/// Increases in local display order within one chat. Gaps are allowed.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct RowId(pub u64);

/// Chosen by the window to recognize the answer to a text it submitted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ticket(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RequestId(pub u64);

/// Names one call for as long as the program runs, so no order can reach a later one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallId {
    /// I called, with this ticket.
    Mine(Ticket),
    /// The friend called. Core counts these.
    Theirs(u64),
}

/// My two switches in a call. The microphone is open only while both are off, so switching `deaf`
/// off brings back what `muted` says.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Voice {
    pub muted: bool,
    /// Silences the friend and my microphone.
    pub deaf: bool,
}

/// There is no audio in either direction before `Connecting`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallPhase {
    /// I called. The friend hasn't answered.
    Calling,
    /// The friend called. I haven't answered.
    Ringing,
    /// Both of us agreed.
    Connecting,
    Talking,
}

/// A call as it is right now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CallState {
    pub id: CallId,
    pub chat: ChatId,
    pub phase: CallPhase,
    /// What is in effect, not what was asked for.
    pub voice: Voice,
}

/// What the microphone or the speaker really does in a call, whatever the switches say.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Device {
    /// Closed, and the system has confirmed it.
    #[default]
    Off,
    /// The system is asking me about the microphone. The friend can't hear me yet.
    #[cfg(any(test, target_os = "macos"))]
    Asking,
    Opening,
    /// It runs, and the system has come back for sound since. That doesn't mean that anybody hears
    /// something.
    On,
    /// The system doesn't let Damson use it. I can change that in its settings.
    Denied,
    /// The system doesn't let Damson use it, and I can't change that.
    Restricted,
    /// There is none, or it is busy or broken.
    Missing,
    /// No sound passes anymore, but the system hasn't confirmed yet that it is closed.
    Stopping,
    /// Closing it failed or took too long, so it can still be on.
    Stuck,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallEnd {
    /// I ended it, also by going offline, by removing or blocking the friend, or by quitting.
    Mine,
    /// The friend hung up.
    Theirs,
    /// The friend stopped calling before I answered.
    Missed,
    /// The friend declined or is in another call. They don't tell me which.
    Declined,
    NoAnswer,
    /// We called each other at the same time.
    Crossed,
    NotConnected,
    /// The connection broke.
    Lost,
    /// A device couldn't be closed. The last `Tell::Sound` says which one. There is no other call
    /// before a restart.
    DeviceStuck,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Profile {
    pub id: ProfileId,
    pub name: String,
}

/// Why a profile wasn't created or opened.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProfileProblem {
    /// Another running Damson has it open.
    InUse,
    NameNotValid,
    DiskFull,
    StorageUnavailable,
    KeysUnavailable,
    /// An older version of the program saved the messages, and this one can't read them.
    OlderHistory,
    /// A newer version of the program saved the messages.
    NewerHistory,
    IncompleteHistory,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Layout {
    #[default]
    List,
    Shelf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Appearance {
    pub dark: bool,
    pub layout: Layout,
    pub compact: bool,
    pub zoom: u16,
}

impl Appearance {
    pub fn normalized(mut self) -> Self {
        if !matches!(self.zoom, 100 | 125 | 150) {
            self.zoom = Self::default().zoom;
        }
        self
    }
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            dark: false,
            layout: Layout::List,
            compact: false,
            zoom: 100,
        }
    }
}

/// My own connection. A friend's is their `Presence`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Connection {
    Offline,
    Online,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Presence {
    Online,
    /// The connection broke and core is trying to restore it.
    Reconnecting,
    Offline,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Playing {
    pub game: String,
    pub minutes: u32,
}

/// Removed and blocked conversations keep local history but cannot reconnect.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bond {
    Friend,
    Removed,
    Blocked,
}

#[derive(Clone, Eq, PartialEq)]
pub enum Management {
    /// Local nickname. An empty string restores the original name.
    Rename(String),
    Remove,
    Block,
    /// Keep the conversation removed until a new invitation is accepted.
    Unblock,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManageProblem {
    NameNotValid,
    NotAllowed,
    /// Installed, but persistence across a restart could not be confirmed.
    DurabilityUnknown,
    Storage(Problem),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Chat {
    pub id: ChatId,
    /// Display name on this computer.
    pub name: String,
    /// Original name, before any local nickname.
    pub given: String,
    pub bond: Bond,
    pub presence: Presence,
    pub playing: Option<Playing>,
    /// What the friend wrote about themselves. May be empty.
    pub status: String,
    pub verified: bool,
    pub typing: bool,
    pub unread: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Delivery {
    /// Saved locally and awaiting a new send attempt.
    Queued,
    Sending,
    /// The message may have arrived.
    Unconfirmed,
    Delivered,
    /// The saved confirmation belongs to something else. Counts as unconfirmed.
    Mismatched,
}

#[derive(Clone, Eq, PartialEq)]
pub enum Body {
    Theirs(String),
    Mine(String, Delivery),
    File {
        mine: bool,
        name: FileName,
        size: u64,
        state: FileState,
    },
    /// The record is damaged. Only its place is known.
    Unreadable,
}

#[derive(Clone, Eq, PartialEq)]
pub struct Row {
    pub id: RowId,
    /// When this computer saved it, in UTC seconds. Only for display, never for the order.
    pub at: Option<i64>,
    pub body: Body,
}

/// Whether the window knows this file better than the disk, which keeps how it ended but not why.
fn says_more(known: &Row, row: &Row) -> bool {
    use FileState::{Saved, Stopped, Unconfirmed};
    let (Body::File { state: old, .. }, Body::File { state: new, .. }) = (&known.body, &row.body)
    else {
        return false;
    };
    matches!(
        (old, new),
        (Saved(Some(_)), Saved(None))
            | (Stopped(Some(_)), Stopped(None))
            | (Unconfirmed(Some(_)), Unconfirmed(None))
    )
}

/// A recovered insert can arrive after newer rows. Reopening or confirming a known
/// message must update that same position in both the worker and the window.
pub fn put(rows: &mut Vec<Row>, row: Row) {
    match rows.binary_search_by_key(&row.id, |known| known.id) {
        Ok(at) if says_more(&rows[at], &row) => {}
        Ok(at) => rows[at] = row,
        Err(at) => rows.insert(at, row),
    }
}

pub const MAX_QUERY_CHARS: usize = 256;

/// First matching character in the original message. A lowercase mapping
/// can expand one character into several, so its offsets are not reusable.
pub fn match_start(text: &str, lowercase_query: &str) -> Option<usize> {
    if lowercase_query.is_empty() {
        return None;
    }
    let lower = zeroize::Zeroizing::new(text.to_lowercase());
    let offset = lower.find(lowercase_query)?;
    if text.is_ascii() {
        return Some(offset);
    }
    let mut remaining = lower[..offset].chars().count();
    text.chars().position(|ch| {
        let n = ch.to_lowercase().count();
        if remaining < n {
            return true;
        }
        remaining -= n;
        false
    })
}

/// Why a text wasn't sent or messages can't be shown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Problem {
    NotConnected,
    OutboxFull,
    Empty,
    TooLong,
    DiskFull,
    StorageBusy,
    StorageUnavailable,
    KeysUnavailable,
    /// An older version of the program saved the messages, and this one can't read them.
    OlderHistory,
    /// A newer version of the program saved the messages.
    NewerHistory,
    IncompleteHistory,
    /// The saved message is damaged. It is neither sent again nor confirmed.
    DamagedRecord,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodeProblem {
    /// Rejected before contacting anyone.
    NotValid,
    /// Unreachable, expired, revoked or used. The cause is unknown.
    NotFound,
    NotConnected,
    Blocked,
    Stopped,
    Declined,
    /// It isn't known whether both sides saved the friendship.
    Uncertain,
}

/// What became of my answer to a request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Answered {
    /// Both sides saved the friendship.
    Accepted(ChatId),
    Declined,
    /// The request ended or changed before approval could start.
    Gone,
    /// It isn't known whether both sides saved the friendship.
    Uncertain,
}

#[derive(Clone, Eq, PartialEq)]
pub struct Invitation {
    pub code: String,
    /// In UTC seconds.
    pub expires: i64,
}

/// Warn about common display-name collisions. This comparison is advisory
/// only. Identity and verification always use the authenticated public key.
pub fn same_name(left: &str, right: &str) -> bool {
    fn label(text: &str) -> String {
        let mut result = String::new();
        let mut space = false;
        for c in text.chars() {
            // Some fonts render these formatting characters with zero width.
            if matches!(c, '\u{ad}' | '\u{34f}' | '\u{115f}' | '\u{1160}' |
                '\u{180b}'..='\u{180f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' |
                '\u{ffa0}' | '\u{e0000}'..='\u{e0fff}')
            {
                continue;
            }
            if c.is_whitespace() {
                space = !result.is_empty();
                continue;
            }
            if space {
                result.push(' ');
                space = false;
            }
            result.push(c);
        }
        result.to_lowercase()
    }
    label(left) == label(right)
}

/// A matching display name never proves who is asking.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestMatch {
    New,
    SameName,
    SameKey,
    /// A removed contact asked to be added again with the original key.
    Returning,
}

/// Somebody used my invitation and waits for my answer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    pub id: RequestId,
    pub known: RequestMatch,
    pub name: String,
    pub at: i64,
}

/// A draft edited before the window learned the outcome of this send.
#[derive(Clone, Eq, PartialEq)]
pub struct Sending {
    pub ticket: Ticket,
    /// What remains if the submitted part was saved as a message.
    pub rest: String,
}

/// From the window to core. Nothing here waits for an answer.
#[derive(Clone, Eq, PartialEq)]
pub enum Ask {
    /// Creates a profile with this name and opens it. 1 to 32 characters after trimming spaces,
    /// without control characters or direction overrides.
    CreateProfile(String),
    /// One profile for as long as the program runs. Opening it also goes online.
    OpenProfile(ProfileId),
    SetAppearance {
        ticket: Ticket,
        value: Appearance,
    },
    GoOnline,
    GoOffline,
    Manage {
        chat: ChatId,
        ticket: Ticket,
        change: Management,
    },
    /// Try this friend again now.
    Reconnect(ChatId),
    /// One search at a time across all chats. Empty text cancels it.
    Search {
        chat: ChatId,
        ticket: Ticket,
        text: String,
    },
    /// The newest page.
    Open(ChatId),
    /// The page before the oldest one that was handed out.
    Older(ChatId),
    /// Everything up to this message was on the screen in a focused window. Only for the local
    /// count of unread messages.
    Seen {
        chat: ChatId,
        through: RowId,
    },
    /// Empty text clears the draft. Keep all the text if the send failed.
    KeepDraft {
        chat: ChatId,
        ticket: Ticket,
        text: String,
        sending: Option<Sending>,
    },
    Send {
        chat: ChatId,
        ticket: Ticket,
        text: String,
    },
    SendFile {
        chat: ChatId,
        ticket: Ticket,
        path: std::path::PathBuf,
    },
    AnswerFile {
        chat: ChatId,
        offer: OfferId,
        answer: FileAnswer,
    },
    StopFile {
        chat: ChatId,
        row: RowId,
    },
    Invite,
    Revoke,
    Join {
        ticket: Ticket,
        code: String,
    },
    StopJoining {
        ticket: Ticket,
    },
    Answer {
        request: RequestId,
        accept: bool,
    },
    /// Calls this friend. The call is `CallId::Mine(ticket)` from here on.
    Call {
        chat: ChatId,
        ticket: Ticket,
    },
    /// Only while it rings. An order with a call that is over changes nothing.
    AnswerCall(CallId),
    /// Cancels, declines or hangs up, in every phase.
    EndCall(CallId),
    SetVoice {
        call: CallId,
        voice: Voice,
    },
    /// Asks for my value, which the friend enters on their side.
    Compare(ChatId),
    /// The value that the friend read out, without spaces. It differs from mine.
    Verify {
        chat: ChatId,
        value: String,
    },
    /// Save, disconnect and say `Stopped`.
    Shutdown,
}

/// From core to the window.
#[derive(Clone, Eq, PartialEq)]
pub enum Tell {
    /// The profiles on this computer, once after the start and whenever they change.
    Profiles(Vec<Profile>),
    /// Once before Opened. The profile picker uses the initial window defaults.
    Appearance(Appearance),
    Opened(Profile),
    /// Loaded drafts arrive after Opened and before the first Chats.
    Draft {
        chat: ChatId,
        text: String,
    },
    DraftUnavailable {
        chat: ChatId,
        why: Problem,
    },
    DraftKept {
        chat: ChatId,
        ticket: Ticket,
        result: Result<(), Problem>,
    },
    AppearanceSaved {
        ticket: Ticket,
        result: Result<(), ProfileProblem>,
    },
    /// Nothing is open. The person can try again or choose another one.
    NotOpened(ProfileProblem),
    Connection(Connection),
    /// In the order they are shown: the newest message on top, then chats without messages. Core
    /// orders them, because a computer's clock can jump.
    Chats(Vec<Chat>),
    /// On success the updated list has already been sent.
    Managed {
        chat: ChatId,
        ticket: Ticket,
        result: Result<(), ManageProblem>,
    },
    /// `older` says whether it belongs above the rows that are already there.
    Page {
        chat: ChatId,
        rows: Vec<Row>,
        older: bool,
        more: bool,
    },
    /// Up to 50 matches, newest first. Does not advance chat history or mark it read.
    Found {
        chat: ChatId,
        ticket: Ticket,
        rows: Vec<Row>,
        more: bool,
        /// At least one record on the searched pages was unreadable.
        incomplete: bool,
    },
    NotSearched {
        chat: ChatId,
        ticket: Ticket,
        why: Problem,
    },
    /// Insert or update a row in local display order.
    Row {
        chat: ChatId,
        row: Row,
    },
    /// The text is saved. The draft can go.
    Saved {
        chat: ChatId,
        ticket: Ticket,
    },
    /// Nothing was saved or sent. The draft stays.
    Refused {
        chat: ChatId,
        ticket: Ticket,
        why: Problem,
    },
    /// It isn't known yet whether the text was saved. `Saved` or `Refused` follows. Until then the
    /// draft stays and nothing else can be sent in this chat.
    Checking {
        chat: ChatId,
        ticket: Ticket,
    },
    NoHistory {
        chat: ChatId,
        why: Problem,
    },
    /// A failure reading pending texts stops delivery in order. None clears it.
    OutboxPaused {
        chat: ChatId,
        why: Option<Problem>,
    },
    /// A message of this friend couldn't be saved and wasn't confirmed to them. `None` clears it.
    NotReceived {
        chat: ChatId,
        why: Option<Problem>,
    },
    /// A durable outgoing file row preceded this event.
    FileSent {
        chat: ChatId,
        ticket: Ticket,
    },
    FileRefused {
        chat: ChatId,
        ticket: Ticket,
        why: FileProblem,
    },
    FileOffer {
        chat: ChatId,
        offer: OfferId,
        name: FileName,
        size: u64,
    },
    /// A recoverable failure. Keep the offer open.
    FileNotSaved {
        chat: ChatId,
        offer: OfferId,
        why: FileProblem,
    },
    FileGone {
        chat: ChatId,
        offer: OfferId,
    },
    Invitation(Option<Invitation>),
    NoInvitation(Problem),
    Requests(Vec<Request>),
    Answered {
        request: RequestId,
        how: Answered,
    },
    /// The invitation listener acknowledged the request.
    Asked {
        ticket: Ticket,
    },
    /// The chat appears only after both sides saved the friendship.
    Joined {
        ticket: Ticket,
        result: Result<ChatId, CodeProblem>,
    },
    /// After every change to a call, and after every `SetVoice` for it.
    Call(CallState),
    /// After every change to a device, until the call has ended.
    Sound {
        call: CallId,
        mic: Device,
        speaker: Device,
    },
    /// Once for each call, also if it never started. Nothing about it follows. After a call with
    /// sound it waits until the devices are closed.
    CallEnded {
        call: CallId,
        why: CallEnd,
    },
    /// My value for this friend.
    Comparison {
        chat: ChatId,
        value: String,
    },
    /// Whether the friend's value was right. If not, they no longer count as verified. An error says
    /// nothing about the value, only that the result couldn't be saved.
    Verification {
        chat: ChatId,
        result: Result<bool, Problem>,
    },
    /// Everything is closed. The program can end.
    Stopped,
}

#[cfg(test)]
mod tests {
    #[test]
    fn display_name_warnings_tolerate_spacing_and_invisible_characters() {
        for text in [
            "ALi\u{ad}ce  A",
            "alice\u{a0}a",
            "\u{115f}Alice\u{fe0f} A",
            "Al\u{34f}ice \u{180b} A\u{e0041}",
        ] {
            assert!(super::same_name(text, "Alice A"));
        }
        assert!(!super::same_name("Alice A", "Alice B"));
        assert!(!super::same_name("Alice A", "AliceA"));
    }
}
