//! Defines the command and event boundary between the UI and the profile worker.
//! The protocol uses process-local handles for chats, messages and requests.
//! Slint types and persistent peer and message identifiers stay on their respective sides.
//!
//! Payloads containing messages, invitation codes or verification values omit
//! `Debug` to avoid exposing their contents through routine diagnostic output.

pub use damson_core::file::FileName;
pub use damson_core::social::{SMILEYS, Smileys};
pub use damson_core::sqlite::Reactions;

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
    Changed,
    Folder,
    Full,
    PictureStorage,
    Write,
    Leftover,
    History,
    Preview,
}

pub use crate::picture::{Frame as PictureFrame, Picture};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Downloads {
    Never,
    Images,
    All,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MediaSettings {
    pub downloads: Downloads,
    pub autoplay_gifs: bool,
    /// Draw messages of nothing but typed smileys as pictures.
    pub smileys: bool,
}

impl Default for MediaSettings {
    fn default() -> Self {
        Self {
            downloads: Downloads::Never,
            autoplay_gifs: true,
            smileys: true,
        }
    }
}

/// How this computer reports news. Friends are never told about these choices.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Alerts {
    /// Do Not Disturb. Unread counts and pending requests are kept.
    pub quiet: bool,
    pub banners: bool,
    pub sounds: bool,
    /// Include the text of a message in its banner.
    pub previews: bool,
}

/// What friends can see. Their applications delete a picture that is withdrawn.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Shares {
    pub picture: bool,
    pub status: bool,
    pub typing: bool,
    /// Off unless the user chooses it. Independent of `Delivery::Delivered`.
    pub read: bool,
}

impl Default for Shares {
    fn default() -> Self {
        Self {
            picture: true,
            status: true,
            typing: true,
            read: false,
        }
    }
}

impl Default for Alerts {
    fn default() -> Self {
        Self {
            quiet: false,
            banners: true,
            sounds: true,
            previews: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum MediaKind {
    Picture(crate::picture::Kind),
    Clip,
}

/// Files matching this filter still require a successful isolated decode.
pub fn previewable(name: &FileName, size: u64) -> bool {
    preview_kind(name, size).is_some()
}

/// An unavailable decoder must leave the offer open for manual Save.
/// Files already kept on this device can still be exported.
pub(crate) fn preview_kind(name: &FileName, size: u64) -> Option<MediaKind> {
    let kind = media_kind(name, size)?;
    let available = match kind {
        MediaKind::Picture(_) => crate::previews_supported(),
        MediaKind::Clip => crate::clips_supported(),
    };
    available.then_some(kind)
}

pub(crate) fn media_kind(name: &FileName, size: u64) -> Option<MediaKind> {
    use crate::picture::{Kind, MAX_INPUT};
    if !(1..=MAX_INPUT as u64).contains(&size) {
        return None;
    }
    let (_, extension) = name.as_str().rsplit_once('.')?;
    Some(match extension.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => MediaKind::Picture(Kind::Jpeg),
        "png" => MediaKind::Picture(Kind::Png),
        "gif" => MediaKind::Picture(Kind::Gif),
        "mp4" => MediaKind::Clip,
        _ => return None,
    })
}

#[derive(Clone, Eq, PartialEq)]
pub enum FileAnswer {
    View,
    Save(std::path::PathBuf),
    Decline,
}

#[derive(Clone, Eq, PartialEq)]
pub enum FileState {
    Waiting,
    /// Bytes written on the receiving side.
    Transferring(u64),
    /// Cancellation is no longer available once the sender emits the end marker.
    Finishing,
    /// The new local name if a collision required a numbered copy.
    Saved(Option<String>),
    /// A durable copy in the profile, independent of any later export.
    Retained {
        width: u32,
        height: u32,
    },
    Stopped(Option<FileProblem>),
    Unconfirmed(Option<FileProblem>),
}

/// Local profile handle.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ProfileId(pub u64);

/// Conversation handle scoped to the open profile.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ChatId(pub u64);

/// Increases in local display order within one chat. Gaps are allowed.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct RowId(pub u64);

/// Correlates a UI command with its asynchronous result.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Ticket(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct RequestId(pub u64);

/// Distinguishes concurrent signaling and late events across successive calls.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CallId {
    /// Outgoing call identified by the UI's submission ticket.
    Mine(Ticket),
    /// Incoming call identified by the worker's sequence number.
    Theirs(u64),
}

/// Only a live, confirmed call can advertise a source or watch a share.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Casting {
    #[default]
    Off,
    Choosing,
    Live {
        audio: bool,
        viewer: bool,
    },
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenOffer {
    pub id: u32,
    pub audio: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sharing {
    pub available: bool,
    pub local: Casting,
    pub remote: Option<ScreenOffer>,
    pub watching: bool,
    pub view_failed: bool,
}

/// Capture requires both flags to be clear. Deafen preserves the mute
/// preference so restoring playback cannot implicitly unmute the microphone.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Voice {
    pub muted: bool,
    /// Suppress both capture and playback.
    pub deaf: bool,
}

/// Who is speaking in a call, judged from the sound on this computer.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Speaking {
    pub mine: bool,
    pub friend: bool,
}

/// Signaling phase, independent of OS device availability.
/// Ringing and dialing never authorize microphone capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallPhase {
    /// Outgoing call awaiting the peer's answer.
    Calling,
    /// Incoming call awaiting local consent.
    Ringing,
    /// Both participants have agreed. Session activation is still pending.
    Connecting,
    Talking,
}

/// Worker snapshot for a specific call and conversation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CallState {
    pub id: CallId,
    pub chat: ChatId,
    pub phase: CallPhase,
    /// Settings applied by the worker. Newer UI changes may still be pending.
    pub voice: Voice,
}

/// Device status reported separately from the requested call settings.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Device {
    /// Inactive, including devices that were never opened.
    #[default]
    Off,
    /// Awaiting OS microphone permission. Capture remains disabled.
    #[cfg(any(test, target_os = "macos"))]
    Asking,
    Opening,
    /// The stream has started and processed a callback. This does not
    /// establish that a remote participant received audible sound.
    On,
    /// The OS denied access. The user may be able to grant permission in settings.
    Denied,
    /// System policy restricts access.
    Restricted,
    /// No usable device is available.
    Missing,
    /// The local audio path is closed while device shutdown is pending.
    Stopping,
    /// Shutdown failed or exceeded its deadline. The device may still be active.
    Stuck,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallEnd {
    /// Local hangup, switch to offline mode, contact removal, block or application shutdown.
    Mine,
    /// The peer ended an active call.
    Theirs,
    /// The incoming call ended before the local user answered.
    Missed,
    /// The protocol does not distinguish rejection from a busy peer.
    Declined,
    NoAnswer,
    /// Both peers initiated calls concurrently.
    Crossed,
    /// The previous call still owns local audio resources.
    AudioBusy,
    NotConnected,
    /// The connection or call liveness check failed.
    Lost,
    /// The last `Tell::Sound` identifies the device whose shutdown could not
    /// be confirmed. Further calls require a restart.
    DeviceStuck,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Profile {
    pub id: ProfileId,
    pub name: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatusProblem {
    Invalid,
    Storage(ProfileProblem),
}

/// Stable action number in the encrypted profile.
pub const PUSH_TO_TALK: u16 = 11;

/// A stored override. Missing actions use their defaults and empty keys
/// explicitly clear them. Modifier bits are Primary, Shift, Alt and Secondary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyEntry {
    pub action: u16,
    pub modifiers: u8,
    pub key: String,
}

/// Failures during profile creation, loading or updates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProfileProblem {
    /// Another process holds the profile lock.
    InUse,
    NameNotValid,
    InvalidKeybindings,
    DiskFull,
    StorageUnavailable,
    KeysUnavailable,
    /// The history format is too old for this reader.
    OlderHistory,
    /// The history format requires a newer reader.
    NewerHistory,
    IncompleteHistory,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Layout {
    #[default]
    List,
    Shelf,
}

/// Order of the chat list. Favorites always come first.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Order {
    #[default]
    Newest,
    Connected,
    Name,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Appearance {
    pub dark: bool,
    pub layout: Layout,
    pub compact: bool,
    pub zoom: u16,
    pub order: Order,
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
            order: Order::Newest,
        }
    }
}

/// Availability of the local profile. Each remote contact has a separate `Presence`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Connection {
    Offline,
    Online,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Presence {
    Online,
    /// Connection lost. The worker is attempting to reconnect.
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
    /// Suppress alerts about this friend on this computer.
    Mute(bool),
    /// Keep the chat at the top of the list.
    Favorite(bool),
    /// Alert when this friend comes online.
    OnlineAlert(bool),
    /// Private note about this person. An empty string deletes it.
    Note(String),
}

/// Characters of a private note.
const MAX_NOTE: usize = 256;

/// A note as it is saved: one paragraph with single spaces. None if it is too
/// long or has control characters.
pub fn note(text: &str) -> Option<String> {
    let words: Vec<_> = text.split_whitespace().collect();
    let note = words.join(" ");
    let fits = note.chars().nth(MAX_NOTE).is_none() && !note.contains(char::is_control);
    fits.then_some(note)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManageProblem {
    NameNotValid,
    NoteNotValid,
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
    /// Peer-supplied display name before applying a local alias.
    pub given: String,
    pub bond: Bond,
    pub presence: Presence,
    pub playing: Option<Playing>,
    /// Profile bio supplied by the connected friend.
    pub status: String,
    pub verified: bool,
    pub muted: bool,
    pub favorite: bool,
    pub online_alert: bool,
    /// Private note of this user. It never leaves this computer.
    pub note: String,
    pub typing: bool,
    /// Connected with a version that shows neither replies nor reactions.
    pub plain: bool,
    /// Number of the picture in the interface, which fills it in. Zero for none.
    pub face: i32,
    pub unread: u32,
    pub route: Route,
}

/// Status of the local routing record at the last relay connection attempt.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Route {
    #[default]
    Ready,
    /// The contact was paired without a record, or the record was not restored
    /// with the profile. Nothing on this computer tells the two apart.
    Missing,
    /// The record is incomplete or fails authentication.
    Damaged,
    /// A failed read or write will be retried automatically.
    Unavailable,
    /// The local journal belongs to a later routing day.
    ClockBehind,
}

impl Route {
    /// Only another pairing creates a usable record. Starting an empty one
    /// would accept advertisements that the lost record had superseded.
    pub fn needs_pairing(self) -> bool {
        matches!(self, Self::Missing | Self::Damaged)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Delivery {
    /// Saved locally and awaiting a new send attempt.
    Queued,
    Sending,
    /// No durable matching receipt is available. The recipient may have saved the message.
    Unconfirmed,
    Delivered,
    /// The stored receipt does not match this message. Never display it as delivered.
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
    /// Preserve the row position when the stored content cannot be decoded.
    Unreadable,
}

#[derive(Clone, Eq, PartialEq)]
pub struct Row {
    pub id: RowId,
    /// Local persistence time in Unix seconds, or `None` if unrecorded. Row IDs determine order.
    pub at: Option<i64>,
    pub body: Body,
    pub quote: Option<Quote>,
    pub reactions: Reactions,
}

impl Row {
    pub fn new(id: RowId, body: Body) -> Self {
        Self {
            id,
            at: None,
            body,
            quote: None,
            reactions: Reactions::default(),
        }
    }
}

/// The earlier text that a reply answers.
#[derive(Clone, Eq, PartialEq)]
pub struct Quote {
    pub mine: bool,
    /// Its row and beginning on one line, or `None` if it isn't stored here.
    pub found: Option<(RowId, String)>,
}

/// Retain live transfer details when a history reload provides only the stored outcome.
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

/// Message submission, storage and retrieval errors.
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
    /// The history format is too old for this reader.
    OlderHistory,
    /// The history format requires a newer reader.
    NewerHistory,
    IncompleteHistory,
    /// A damaged stored message must not be retried or acknowledged.
    DamagedRecord,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodeProblem {
    /// Validation failed before any network request.
    NotValid,
    /// The code expired, was revoked or used, or the inviter became unreachable.
    /// Contact can also be lost after the inviter receives the request.
    NotFound,
    NotConnected,
    AlreadyConnected,
    Blocked,
    ContactLimit,
    Stopped,
    Declined,
    /// An incomplete friendship has a local retry record.
    Pending,
    /// The worker could not confirm that both profiles saved the friendship.
    Uncertain,
}

/// Outcome of responding to an incoming friend request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Answered {
    /// Both sides saved the friendship.
    Accepted(ChatId),
    Declined,
    /// An existing or starting session for this identity takes precedence.
    AlreadyConnected,
    /// The request ended or changed before approval could start.
    Gone,
    /// No approval was sent because the local profile cannot add a new key.
    ContactLimit,
    /// Approval left a local retry record.
    Pending,
    /// Persistence on both devices could not be confirmed.
    Uncertain,
}

#[derive(Clone, Eq, PartialEq)]
pub struct Invitation {
    pub code: String,
    /// Expiration time in Unix seconds.
    pub expires: i64,
}

/// Characters that most fonts draw with zero width: Default_Ignorable_Code_Point
/// of Unicode, line and paragraph separators, and annotation characters.
pub fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// Warn about common display-name collisions. This comparison is advisory
/// only. Identity and verification always use the authenticated public key.
pub fn same_name(left: &str, right: &str) -> bool {
    fn label(text: &str) -> String {
        let mut result = String::new();
        let mut space = false;
        for c in text.chars() {
            if invisible(c) {
                continue;
            }
            // The empty Braille pattern looks like a space.
            if c.is_whitespace() || c == '\u{2800}' {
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

/// A display-name match alone cannot authenticate a requester.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestMatch {
    New,
    SameName,
    /// The authenticated key belongs to this local conversation.
    SameKey(ChatId),
    /// A removed contact asked to be added again with the original key.
    Returning,
}

/// Incoming request awaiting a local decision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    pub id: RequestId,
    pub known: RequestMatch,
    pub name: String,
    pub at: i64,
}

/// A locally saved introduction has a stable row ID and a separate retry token.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Unfinished {
    pub id: u64,
    pub name: String,
    pub state: Resume,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Resume {
    Ready(u64),
    Trying,
    Failed(u64),
    Unavailable(u64),
    ClockBehind(u64),
    /// The route record is missing or damaged. Only a new code can help.
    Lost,
}

/// Alternate draft state for an edit made while a send is pending.
#[derive(Clone, Eq, PartialEq)]
pub struct Sending {
    pub ticket: Ticket,
    /// Remainder to store if the submitted text was committed.
    pub rest: String,
}

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
pub enum ClipState {
    Opening,
    Playing { at_ms: u32, waiting: bool },
    Paused { at_ms: u32 },
    Ended,
    Failed(FileProblem),
}

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
pub enum AgentAction {
    Read,
    Draft,
    Send,
}

#[derive(Clone, Copy, Eq, PartialEq, Debug, Default)]
pub enum AgentPermission {
    #[default]
    Never,
    Ask,
    Always,
}

#[derive(Clone, Eq, PartialEq)]
pub enum AgentCommand {
    Connect {
        session: u64,
    },
    Disconnect {
        session: u64,
    },
    Set {
        session: u64,
        chat: ChatId,
        action: AgentAction,
        permission: AgentPermission,
    },
    Answer {
        session: u64,
        request: u64,
        allow: bool,
    },
}

#[derive(Clone, Default, Eq, PartialEq)]
pub struct AgentState {
    pub session: u64,
    pub code: String,
    pub connected: bool,
    pub grants: Vec<AgentGrant>,
    pub pending: Option<AgentPrompt>,
}

#[derive(Clone, Eq, PartialEq)]
pub struct AgentGrant {
    pub chat: ChatId,
    pub handle: String,
    pub read: AgentPermission,
    pub draft: AgentPermission,
    pub send: AgentPermission,
    pub limited: bool,
    pub reads: u32,
    pub drafts: u32,
    pub sends: u32,
}

#[derive(Clone, Eq, PartialEq)]
pub struct AgentPrompt {
    pub request: u64,
    pub chat: ChatId,
    pub action: AgentAction,
    pub text: String,
}

#[derive(Clone, Eq, PartialEq)]
pub enum AgentEvent {
    State(AgentState),
    Draft { chat: ChatId, text: String },
}

/// Whether approved relays can carry an introduction. The three failures stay
/// apart because each one needs different advice.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RelayStatus {
    /// A check is running. Another status always follows.
    Checking,
    /// The verified list has fewer than two active relays.
    Empty,
    /// The list couldn't be refreshed and no saved copy is usable.
    Unavailable,
    /// The list names relays, but too few of them answer.
    Unreachable,
    Ready,
}

/// Asynchronous UI commands. The worker reports outcomes through `Tell`.
#[derive(Clone, Eq, PartialEq)]
pub enum Ask {
    Agent(AgentCommand),
    Hub(crate::runtime::agenthub::Request),
    PlayClip {
        chat: ChatId,
        row: RowId,
        play: u64,
        muted: bool,
    },
    SetClip {
        play: u64,
        paused: bool,
        muted: bool,
    },
    SeekClip {
        play: u64,
        to_ms: u32,
    },
    ClipShown {
        play: u64,
        frame: u64,
    },
    CloseClip(u64),
    /// Consume the action number for one incomplete introduction.
    ResumePairing(u64),
    /// Forget one incomplete introduction by its row ID.
    DismissPairing(u64),
    /// Create and open a profile. The trimmed name must contain 1 to 32
    /// characters and exclude control characters and direction overrides.
    CreateProfile(String),
    /// Open one profile for this process and bring it online.
    OpenProfile(ProfileId),
    /// Persist before advertising the new value to connected friends.
    SetStatus {
        ticket: Ticket,
        value: String,
    },
    SetMedia {
        ticket: Ticket,
        value: MediaSettings,
    },
    SetAlerts {
        ticket: Ticket,
        value: Alerts,
    },
    SetShares {
        ticket: Ticket,
        value: Shares,
    },
    /// Rename the open profile. The same rules as in `CreateProfile` apply.
    SetName {
        ticket: Ticket,
        value: String,
    },
    /// Show the middle of this picture file to friends, or no picture.
    SetPortrait {
        ticket: Ticket,
        file: Option<std::path::PathBuf>,
    },
    Preview {
        chat: ChatId,
        row: RowId,
    },
    Export {
        chat: ChatId,
        row: RowId,
        folder: std::path::PathBuf,
    },
    SetKeys {
        ticket: Ticket,
        value: Vec<KeyEntry>,
    },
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
    /// Retry the connection to this contact immediately.
    Reconnect(ChatId),
    /// One search at a time across all chats. Empty text cancels it.
    Search {
        chat: ChatId,
        ticket: Ticket,
        text: String,
    },
    /// Load the most recent page of the conversation.
    Open(ChatId),
    /// Fetch the page preceding the oldest row already returned.
    Older(ChatId),
    /// Advance the local read position through the last row visible in the
    /// focused conversation. The friend learns of it only if `Shares::read` is on.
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
        /// Row of the text that this one answers.
        answers: Option<RowId>,
    },
    /// Add a smiley of this user under a text, or take it back.
    React {
        chat: ChatId,
        row: RowId,
        smiley: u32,
    },
    /// Repeat this while the user keeps typing. It ends by itself.
    Typing {
        chat: ChatId,
        on: bool,
    },
    SendFile {
        chat: ChatId,
        ticket: Ticket,
        source: crate::runtime::Selection,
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
    /// Check for approved relays. This can contact the host of the relay list, so
    /// the UI sends it only after a user action. `Tell::Relays` always follows,
    /// even if the worker answers from a recent check.
    RefreshRelays,
    Invite,
    /// Cancel code creation. `Tell::InvitationCanceled` always follows, even
    /// if the code was published or creation failed in the meantime.
    StopInviting,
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
    /// Start an outgoing call identified by `CallId::Mine(ticket)`.
    Call {
        chat: ChatId,
        ticket: Ticket,
    },
    /// Accept only the named call while it is still ringing.
    AnswerCall(CallId),
    /// Cancel, decline or hang up according to the current phase.
    EndCall(CallId),
    /// Open the system picker. On Windows the owning window hosts the dialog.
    StartSharing {
        call: CallId,
        owner: isize,
        audio: bool,
    },
    StopSharing(CallId),
    WatchScreen {
        call: CallId,
        share: u32,
        watch: bool,
    },
    /// Acknowledge presentation so only one frame can wait for the UI.
    ScreenShown {
        call: CallId,
        share: u32,
        frame: u64,
    },
    SetVoice {
        call: CallId,
        voice: Voice,
    },
    /// Request the local value for comparison by the peer.
    Compare(ChatId),
    /// Compare the peer's normalized value against the expected remote value.
    Verify {
        chat: ChatId,
        value: String,
    },
    /// Persist pending changes, disconnect and emit `Tell::Stopped`.
    Shutdown,
}

/// Worker events consumed by the UI in delivery order.
#[derive(Clone, Eq, PartialEq)]
pub enum Tell {
    Agent(AgentEvent),
    Clip {
        play: u64,
        state: ClipState,
    },
    ClipFormat {
        play: u64,
        length_ms: u32,
        sound: bool,
    },
    ClipFrame {
        play: u64,
        frame: u64,
        at_ms: u32,
        picture: Picture,
    },
    /// The optional action number identifies the retry handled by this update.
    Unfinished(Option<u64>, Vec<Unfinished>),
    /// Initial profile list and subsequent changes.
    Profiles(Vec<Profile>),
    /// Apply the profile's appearance before `Opened`. The picker uses application defaults.
    Appearance(Appearance),
    Opened(Profile),
    /// The local profile's saved status, sent immediately after opening.
    Status(String),
    Media(MediaSettings),
    MediaSaved {
        ticket: Ticket,
        result: Result<(), ProfileProblem>,
    },
    Alerts(Alerts),
    AlertsSaved {
        ticket: Ticket,
        result: Result<(), ProfileProblem>,
    },
    Shares(Shares),
    SharesSaved {
        ticket: Ticket,
        result: Result<(), ProfileProblem>,
    },
    NameSaved {
        ticket: Ticket,
        result: Result<String, ProfileProblem>,
    },
    /// The picture of a friend, or of this profile without a chat.
    Portrait {
        chat: Option<ChatId>,
        picture: Option<std::sync::Arc<Picture>>,
    },
    /// `Portrait` with the new picture comes first.
    PortraitSaved {
        ticket: Ticket,
        result: Result<(), FileProblem>,
    },
    Preview {
        chat: ChatId,
        row: RowId,
        result: Result<Picture, FileProblem>,
    },
    Exported {
        chat: ChatId,
        row: RowId,
        result: Result<String, FileProblem>,
    },
    Keys(Vec<KeyEntry>),
    KeysSaved {
        ticket: Ticket,
        result: Result<(), ProfileProblem>,
    },
    StatusSaved {
        ticket: Ticket,
        result: Result<String, StatusProblem>,
    },
    /// The limit of retained identities, including unfinished pairings, once the
    /// profile has reached it. `None` after a place became free.
    ContactLimit(Option<usize>),
    /// Restore saved drafts between `Opened` and the first `Chats` event.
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
    /// No profile was opened. The picker remains available for another attempt.
    NotOpened(ProfileProblem),
    Connection(Connection),
    /// Newest message first, with empty chats last. Preserve the worker's row order
    /// so wall-clock changes cannot reorder conversations.
    Chats(Vec<Chat>),
    /// Successful changes follow the updated contact list.
    Managed {
        chat: ChatId,
        ticket: Ticket,
        result: Result<(), ManageProblem>,
    },
    /// Prepend rows when `older` is set.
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
    /// The last text of this user that the friend reported as read.
    ReadByFriend {
        chat: ChatId,
        row: Option<RowId>,
    },
    NotReacted {
        chat: ChatId,
        why: Problem,
    },
    /// Insert or update a row in local display order.
    Row {
        chat: ChatId,
        row: Row,
    },
    /// The outgoing text is stored locally. Clear only the submitted draft span.
    Saved {
        chat: ChatId,
        ticket: Ticket,
    },
    /// No message was saved or sent. Preserve the draft for editing or retry.
    Refused {
        chat: ChatId,
        ticket: Ticket,
        why: Problem,
    },
    /// The write outcome is uncertain. Retain the draft and block further
    /// text submissions in this chat until `Saved` or `Refused` resolves it.
    Checking {
        chat: ChatId,
        ticket: Ticket,
    },
    NoHistory {
        chat: ChatId,
        why: Problem,
    },
    /// Pause the outbox on read failure to preserve send order. `None` clears the pause.
    OutboxPaused {
        chat: ChatId,
        why: Option<Problem>,
    },
    /// Incoming persistence failed, so no receipt was sent. `None` clears the warning.
    NotReceived {
        chat: ChatId,
        why: Option<Problem>,
    },
    /// The outgoing file row was committed before this event.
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
    /// A recoverable destination error leaves the offer available for another attempt.
    FileNotSaved {
        chat: ChatId,
        offer: OfferId,
        why: FileProblem,
    },
    FileGone {
        chat: ChatId,
        offer: OfferId,
    },
    /// Sent for `Ask::RefreshRelays` and whenever the availability changes.
    Relays(RelayStatus),
    Invitation(Option<Invitation>),
    /// Code creation ended without a code. Also confirms `Ask::StopInviting`.
    InvitationCanceled,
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
    /// Emitted on a call state change and after each `SetVoice` for that call.
    Call(CallState),
    Sharing {
        call: CallId,
        state: Sharing,
    },
    ScreenFrame {
        call: CallId,
        share: u32,
        frame: u64,
        picture: Picture,
    },
    /// Device status changes are scoped to the current call.
    Sound {
        call: CallId,
        mic: Device,
        speaker: Device,
    },
    /// Somebody started or stopped speaking.
    Speaking {
        call: CallId,
        now: Speaking,
    },
    /// The session has stopped carrying voice. A device may still be closing.
    CallClosing(CallId),
    /// Final event emitted once per call attempt, including failed starts. Hangup and
    /// device shutdown share a two-second deadline. Keep the restart warning visible
    /// if a device failed to stop.
    CallEnded {
        call: CallId,
        why: CallEnd,
    },
    /// Local verification value scoped to the selected friendship.
    Comparison {
        chat: ChatId,
        value: String,
    },
    /// A mismatch or a failed write clears verification, even for a previously verified
    /// contact. Report a failed write separately so it cannot be mistaken for a mismatch.
    Verification {
        chat: ChatId,
        result: Result<bool, Problem>,
    },
    /// Worker shutdown completed. The event loop may exit.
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
            "Alice\u{2800}\u{17b4}A\u{fff9}",
            "\u{1d173}Al\u{1bca0}ice A",
        ] {
            assert!(super::same_name(text, "Alice A"));
        }
        assert!(!super::same_name("Alice A", "Alice B"));
        assert!(!super::same_name("Alice A", "AliceA"));
        assert!(super::same_name("\u{3164}\u{2800}", ""));
    }
}
