//! Builds Slint rows, labels and action states from the desktop model. Rendering
//! must preserve the difference between local persistence, remote confirmation
//! and an unknown outcome, even after a connection closes.

use crate::calls::{Call, Stage};
use crate::clips::Clips;
use crate::clock::Moment;
use crate::keys::{Action, Chord, Refusal};
use crate::link::{
    Answered, Body, Bond, CallEnd, CallId, CallPhase, Casting, Chat, ChatId, CodeProblem,
    Connection, Delivery, Device, Downloads, FileName, FileProblem, FileState, ManageProblem,
    Management, MediaKind, Order, Presence, Problem, ProfileProblem, Quote, RelayStatus, Request,
    RequestMatch, Resume, Route, Row, RowId, Smileys, StatusProblem, Unfinished, Voice,
    match_start, media_kind, previewable, same_name,
};
use crate::media::{Export, Previews};
use crate::picture::{MAX_HEIGHT, MAX_WIDTH};
use crate::talks::{
    Compared, Finding, Joining, Offer, Parcel, Relays, Search, Talk, Talks, Trouble,
};
use crate::{CallItem, ChatItem, Hit, Line, ShortcutItem, Shown, UnfinishedItem, smileys};
use chrono::TimeZone;
use slint::StyledText;

/// Minimum gap in seconds before displaying a new timestamp within a conversation.
const PAUSE: i64 = 5 * 60;

pub fn bond(chat: &Chat) -> &'static str {
    match chat.bond {
        Bond::Friend => "friend",
        Bond::Removed => "removed",
        Bond::Blocked => "blocked",
    }
}

/// Choose the connection indicator and hide activity without a connection.
/// Background retries count as disconnected.
pub fn state(chat: &Chat) -> &'static str {
    match chat.presence {
        _ if chat.bond != Bond::Friend => "offline",
        Presence::Offline | Presence::Reconnecting => "offline",
        _ if chat.playing.is_some() => "play",
        Presence::Online => "online",
    }
}

/// The worker reports the bio of a friend only during a connection.
pub fn bio(chat: &Chat) -> &str {
    match state(chat) {
        "offline" => "",
        _ => &chat.status,
    }
}

/// Text below the name. The indicator already shows the connection, so this
/// stays empty for a friend without an activity.
pub fn doing(chat: &Chat) -> String {
    match &chat.playing {
        _ if chat.bond != Bond::Friend => bond(chat).into(),
        Some(playing) if state(chat) == "play" => {
            format!("{}, {}", playing.game, duration(playing.minutes))
        }
        _ => String::new(),
    }
}

/// Lasting facts about the contact for the profile card.
pub fn standing(chat: &Chat) -> &'static str {
    match (chat.bond, chat.verified) {
        (Bond::Friend, false) => "",
        (Bond::Friend, true) => "Verified",
        (Bond::Removed, false) => "Removed",
        (Bond::Removed, true) => "Removed, verified",
        (Bond::Blocked, false) => "Blocked",
        (Bond::Blocked, true) => "Blocked, verified",
    }
}

fn duration(minutes: u32) -> String {
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

/// Fallback avatar when no image is available.
pub fn initial(name: &str) -> String {
    let first = name.trim().chars().next();
    first
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default()
}

fn row(chat: &Chat) -> ChatItem {
    ChatItem {
        id: chat_id(chat.id).into(),
        name: chat.name.as_str().into(),
        initial: initial(&chat.name).into(),
        face: chat.face,
        bond: bond(chat).into(),
        state: state(chat).into(),
        doing: doing(chat).into(),
        brief: match (&chat.playing, state(chat)) {
            (Some(playing), "play") => playing.game.as_str().into(),
            _ => doing(chat).into(),
        },
        unread: i32::try_from(chat.unread).unwrap_or(i32::MAX),
        muted: chat.muted,
        favorite: chat.favorite,
        online_alert: chat.online_alert,
    }
}

/// Filter the contact list for the blocked contacts settings page.
pub fn blocked(talks: &Talks) -> Vec<ChatItem> {
    let blocked = talks.chats.iter().filter(|c| c.bond == Bond::Blocked);
    let mut blocked: Vec<_> = blocked.map(row).collect();
    blocked.sort_by_cached_key(|c| c.name.to_lowercase());
    blocked
}

/// The default sort preserves the worker's conversation order.
pub const ORDERS: [(&str, Order); 3] = [
    ("Newest first", Order::Newest),
    ("Connected first", Order::Connected),
    ("By name", Order::Name),
];

/// Requests behind the notification bell.
pub fn requests(talks: &Talks) -> Vec<ChatItem> {
    let row = |r: &Request| ChatItem {
        id: format!("r{}", r.id.0).into(),
        name: r.name.as_str().into(),
        initial: initial(&r.name).into(),
        state: "asks".into(),
        doing: if talks.answering(r.id) {
            "Sending your answer".into()
        } else {
            request_status(r.known, talks.already_connected(r)).into()
        },
        ..Default::default()
    };
    talks.pending_requests().into_iter().map(row).collect()
}

/// List only conversations. Friend requests have their own list and are never
/// affected by the filter or the sort order.
pub fn list(talks: &Talks, find: &str) -> Vec<ChatItem> {
    let find = find.trim().to_lowercase();
    let wanted = |name: &str| name.to_lowercase().contains(&find);
    let mut chats: Vec<_> = talks.chats.iter().map(row).collect();
    for (item, chat) in chats.iter_mut().zip(&talks.chats) {
        item.unread += i32::from(talks.has_new_offer(chat.id));
    }
    // Stable sorting preserves the worker's order for ties.
    match talks.look.now.order {
        Order::Newest => {}
        Order::Connected => chats.sort_by_key(|c| c.state == "offline"),
        Order::Name => chats.sort_by_cached_key(|c| c.name.to_lowercase()),
    }
    chats.sort_by_key(|c| !c.favorite);
    chats.retain(|c| wanted(&c.name));
    chats
}

/// Insert separators at local day boundaries. Show a delivery check only
/// on the latest outgoing row. Earlier unresolved sends retain their status.
pub fn lines(rows: &[Row], now: i64, zone: &impl TimeZone) -> Vec<Line> {
    let mine = |r: &Row| matches!(r.body, Body::Mine(..) | Body::File { mine: true, .. });
    let newest = rows.iter().rposition(mine);
    let now = Moment::new(zone, now);
    let mut lines = Vec::with_capacity(rows.len() + 8);
    let mut before: Option<Moment> = None;
    for (i, row) in rows.iter().enumerate() {
        let at = row.at.and_then(|at| Moment::new(zone, at));
        let mut first = false;
        if let Some(at) = at {
            if before.is_none_or(|b| !b.is_same_day(at)) {
                lines.push(Line {
                    kind: "day".into(),
                    label: at.day(now).into(),
                    ..Default::default()
                });
                first = true;
            }
            first |= before.is_none_or(|b| at.seconds_since(b) >= PAUSE);
            before = Some(at);
        }
        let (text, mine, delivery) = match &row.body {
            Body::Theirs(text) => (text, false, None),
            Body::Mine(text, delivery) => (text, true, Some(*delivery)),
            Body::File {
                mine,
                name,
                size,
                state,
            } => {
                let mut line = file(*mine, name, *size, state);
                line.id = row.id.0.to_string().into();
                line.clock = at.map(Moment::time).unwrap_or_default().into();
                line.first = first;
                if *mine && matches!(state, FileState::Saved(_)) && newest == Some(i) {
                    line.mark = "delivered".into();
                }
                lines.push(line);
                continue;
            }
            Body::Unreadable => {
                lines.push(Line {
                    kind: "lost".into(),
                    label: "This message can't be read.".into(),
                    ..Default::default()
                });
                continue;
            }
        };
        let (mark, note) = match delivery {
            Some(Delivery::Queued) => {
                let more = matches!(
                    rows.get(i + 1).map(|r| &r.body),
                    Some(Body::Mine(_, Delivery::Queued))
                );
                ("queued", if more { "" } else { "Queued" })
            }
            Some(Delivery::Sending) => ("sending", ""),
            Some(Delivery::Delivered) if newest == Some(i) => ("delivered", ""),
            Some(Delivery::Unconfirmed) => ("", "Not confirmed."),
            Some(Delivery::Mismatched) => {
                ("", "Not confirmed. The saved confirmation doesn't match.")
            }
            _ => ("", ""),
        };
        let quote = row.quote.as_ref().map(|quote| quoted(quote, rows));
        let (quote, quote_id) = quote.unwrap_or_default();
        let set = |smileys: Smileys| smileys.known().0 as i32;
        lines.push(Line {
            kind: "text".into(),
            id: row.id.0.to_string().into(),
            quote: quote.into(),
            quote_id: quote_id.into(),
            quote_mine: row.quote.as_ref().is_some_and(|q| q.mine),
            quote_known: row.quote.as_ref().is_some_and(|q| q.found.is_some()),
            my_smileys: set(row.reactions.mine),
            their_smileys: set(row.reactions.theirs),
            // Render peer-provided text literally to prevent markup interpretation.
            text: StyledText::from_plain_text(text),
            label: text.as_str().into(),
            clock: at.map(Moment::time).unwrap_or_default().into(),
            mark: mark.into(),
            note: note.into(),
            calm: delivery == Some(Delivery::Queued),
            mine,
            first,
            ..Default::default()
        });
    }
    lines
}

/// What a reply shows of the text it answers, and the row to jump to if it is loaded.
fn quoted(quote: &Quote, rows: &[Row]) -> (String, String) {
    let Some((id, text)) = &quote.found else {
        return ("This message isn't available.".into(), String::new());
    };
    let loaded = rows.binary_search_by_key(id, |row| row.id).is_ok();
    let id = if loaded {
        id.0.to_string()
    } else {
        String::new()
    };
    (text.clone(), id)
}

/// Who wrote a text, and its beginning on one line.
pub fn beginning(row: &Row) -> Option<(bool, String)> {
    const MOST: usize = 200;
    let (mine, text) = match &row.body {
        Body::Theirs(text) => (false, text),
        Body::Mine(text, _) => (true, text),
        Body::File { .. } | Body::Unreadable => return None,
    };
    let words: Vec<_> = text.split_whitespace().collect();
    Some((mine, words.join(" ").chars().take(MOST).collect()))
}

/// Note under the last text that the friend reported as read. Its delivery is
/// a separate fact, so an unconfirmed text says only that.
pub fn read(lines: &mut [Line], rows: &[Row], last: Option<RowId>) {
    let Some(id) = last else { return };
    let row = rows.binary_search_by_key(&id, |row| row.id);
    let delivered = |row: &Row| matches!(row.body, Body::Mine(_, Delivery::Delivered));
    if !row.is_ok_and(|at| delivered(&rows[at])) {
        return;
    }
    let id = id.0.to_string();
    if let Some(line) = lines.iter_mut().find(|line| line.id == id.as_str()) {
        (line.note, line.calm) = ("Read".into(), true);
    }
}

pub fn draw_smileys(lines: &mut [Line]) {
    for line in lines.iter_mut().filter(|line| line.kind == "text") {
        if !smileys::alone(&line.label).is_empty() {
            line.kind = "smileys".into();
        }
    }
}

/// Transfer state determines the progress, explanation and available controls.
/// Keep the offered name visible even when the file was saved under another name.
fn file(mine: bool, name: &FileName, size: u64, state: &FileState) -> Line {
    let whole = bytes(size, size);
    let done = |written: u64| {
        let part = if size == 0 {
            1.0
        } else {
            written as f64 / size as f64
        };
        part.min(1.0) as f32
    };
    let (mut detail, mut note, mut moving, mut part) = (whole.clone(), String::new(), false, 0.0);
    let (mut preview, mut clip) = (None, false);
    let video = media_kind(name, size) == Some(MediaKind::Clip);
    match state {
        FileState::Waiting => {
            moving = true;
            detail = format!("{whole}, not accepted yet");
        }
        FileState::Transferring(written) => {
            (moving, part) = (true, done(*written));
            let unit = whole.rsplit(' ').next().unwrap_or_default();
            let number = bytes(*written, size);
            let number = number.strip_suffix(unit).unwrap_or(&number).trim_end();
            detail = format!("{number} of {whole}");
        }
        FileState::Finishing => {
            part = 1.0;
            detail = "Finishing".into();
        }
        FileState::Saved(None) if mine => {}
        FileState::Saved(None) => detail = format!("{whole}, saved"),
        FileState::Saved(Some(name)) => detail = format!("{whole}, saved as {name}"),
        FileState::Retained { width, height } => {
            detail = format!("{whole}, stored in chat");
            preview = Some((*width, *height));
            clip = video;
        }
        FileState::Stopped(None) => detail = format!("{whole}, stopped"),
        FileState::Stopped(Some(why)) => {
            detail = format!("{whole}, stopped");
            note = transfer_outcome(*why, video).into();
        }
        FileState::Unconfirmed(why) => {
            note = if mine {
                "Not confirmed. It may have arrived.".into()
            } else {
                "Not confirmed. It may be in your folder.".into()
            };
            if let Some(why) = why {
                note = format!("Not confirmed. {}", transfer_outcome(*why, video));
            }
        }
    }
    let (start, end) = name.shown();
    let (mut wide, mut high) = preview.map_or((0.0, 0.0), |(w, h)| preview_size(w, h));
    if clip {
        (wide, high) = (wide.max(PLAYER.0), high.max(PLAYER.1));
    }
    Line {
        kind: if preview.is_some() { "picture" } else { "file" }.into(),
        clip,
        wide,
        high,
        label: name.as_str().into(),
        file: start.into(),
        file_end: end.into(),
        detail: detail.into(),
        note: note.into(),
        bar: matches!(state, FileState::Transferring(_) | FileState::Finishing),
        part,
        moving,
        mine,
        ..Default::default()
    }
}

/// Pending offers remain separate from durable history rows.
pub fn offered(offer: &Offer) -> Line {
    let (start, end) = offer.name.shown();
    Line {
        kind: "file".into(),
        id: offer.id.0.to_string().into(),
        label: offer.name.as_str().into(),
        file: start.into(),
        file_end: end.into(),
        detail: bytes(offer.size, offer.size).into(),
        note: offer.problem.map_or("", file_problem).into(),
        offer: true,
        answered: offer.answered,
        elsewhere: offer.problem.is_some_and(elsewhere),
        view: previewable(&offer.name, offer.size),
        ..Default::default()
    }
}

/// Largest preview at 100% scale. The decoder's limit is twice that, which
/// keeps it sharp on a screen with 200% scale.
const PREVIEW: (f32, f32) = (MAX_WIDTH as f32 / 2.0, MAX_HEIGHT as f32 / 2.0);

/// Keep a flat or narrow picture large enough to point at.
const LEAST: f32 = 24.0;

/// Least room for a clip with its controls.
const PLAYER: (f32, f32) = (136.0, 80.0);

/// Reserve the space of a retained picture before its pixels arrive, so the
/// conversation doesn't move.
fn preview_size(width: u32, height: u32) -> (f32, f32) {
    let (width, height) = (width.max(1) as f32, height.max(1) as f32);
    let scale = (PREVIEW.0 / width).min(PREVIEW.1 / height).min(1.0);
    let side = |length: f32| (length * scale).round().max(LEAST);
    (side(width), side(height))
}

/// Add what this session knows about retained files: a picture that can't be
/// shown becomes a file again, and a copy reports its outcome.
pub fn kept(lines: &mut [Line], chat: ChatId, previews: &Previews, clips: &Clips) {
    for line in lines.iter_mut().filter(|l| l.kind == "picture") {
        let Ok(row) = line.id.parse().map(RowId) else {
            continue;
        };
        line.kept = true;
        if previews.failed(row) && !clips.plays(chat, row) {
            line.kind = "file".into();
            line.note = if line.clip {
                "The video can't be shown.".into()
            } else {
                file_problem(FileProblem::Preview).into()
            };
        }
        match previews.exporting(chat, row) {
            Some(Export::Running) => line.answered = true,
            Some(Export::Saved(name)) => {
                line.note = format!("Saved as {name}").into();
                line.calm = true;
            }
            Some(Export::Failed(why)) => {
                line.note = file_problem(*why).into();
                line.elsewhere = elsewhere(*why);
            }
            None => {}
        }
        if let Some(why) = clips.failed(chat, row) {
            (line.note, line.calm) = (unplayed(why).into(), false);
        }
    }
}

fn unplayed(why: FileProblem) -> &'static str {
    match why {
        FileProblem::Preview => "This video can't be played. You can still save it.",
        why => file_problem(why),
    }
}

/// Destination failures that permit retrying in another directory.
fn elsewhere(why: FileProblem) -> bool {
    matches!(why, FileProblem::Folder | FileProblem::Full)
}

/// One frame of a retained picture, or an empty image until it arrives.
pub fn shown(previews: &Previews, id: &str, at: i32) -> Shown {
    let row = id.parse().map(RowId).ok();
    let Some(kept) = row.and_then(|row| previews.shown(row)) else {
        return Shown::default();
    };
    let count = kept.frames.len();
    let at = usize::try_from(at).ok().filter(|at| *at < count);
    let at = at.unwrap_or_default();
    let frame = &kept.frames[at];
    let (delay, still) = if count > 1 {
        (frame.delay_ms, 0)
    } else {
        (0, frame.delay_ms)
    };
    Shown {
        image: frame.image.clone(),
        moves: kept.moves,
        delay: delay as i32,
        length: i32::try_from(still).unwrap_or(i32::MAX),
        next: ((at + 1) % count) as i32,
    }
}

/// Returns an empty string when the isolated decoder is available.
/// Only incoming pictures and screen frames require the decoder.
pub fn unviewable(supported: bool) -> &'static str {
    if supported {
        ""
    } else if cfg!(target_os = "macos") {
        "Pictures and shared screens need macOS 14.4 or later."
    } else {
        "Pictures and shared screens can't be shown on this system."
    }
}

/// Download choices in the order of the settings page.
pub const DOWNLOADS: [Downloads; 3] = [Downloads::Never, Downloads::Images, Downloads::All];

pub fn media_not_saved(problem: ProfileProblem) -> String {
    let why = profile_problem(problem);
    format!("Your choice isn't saved, so nothing downloads automatically. {why}")
}

pub fn alerts_not_saved(problem: ProfileProblem) -> String {
    let why = profile_problem(problem);
    format!("Your choice isn't saved and ends when Damson closes. {why}")
}

/// A name that is not valid was not stored, and the text says why.
pub fn name_problem(problem: ProfileProblem) -> String {
    match problem {
        ProfileProblem::NameNotValid => profile_problem(problem).into(),
        why => format!(
            "Damson couldn't confirm that your name was saved. {}",
            profile_problem(why)
        ),
    }
}

/// Why a file did not become the own profile picture.
pub fn portrait_problem(problem: FileProblem) -> String {
    match problem {
        FileProblem::Preview | FileProblem::NotAFile | FileProblem::InvalidName => {
            "This file can't be used. Choose a PNG, JPEG or GIF picture.".into()
        }
        FileProblem::TooLarge => {
            let limit = crate::picture::MAX_INPUT / (1024 * 1024);
            format!("This file is too large. It can have up to {limit} MiB.")
        }
        FileProblem::Busy => "The picture can't be opened right now. Please try again.".into(),
        FileProblem::Write => "Your picture couldn't be saved.".into(),
        why => file_problem(why).into(),
    }
}

/// Until it is saved, friends see only what both the old and the new choice allow.
pub fn shares_not_saved(problem: ProfileProblem) -> String {
    format!(
        "Your choice couldn't be saved. {}",
        profile_problem(problem)
    )
}

/// Split the attachment name for display and prioritize validation errors over size.
pub fn parcel(parcel: &Parcel, connected: bool) -> (String, String, String) {
    let (start, end) = match &parcel.name {
        Ok(name) => name.shown(),
        Err(name) => (name.as_str(), ""),
    };
    let detail = match (parcel.problem, parcel.size()) {
        (Some(FileProblem::InvalidName), _) => "Rename and reattach this file.".into(),
        (Some(FileProblem::Read), _) => "Can't read file. Attach it again.".into(),
        (Some(FileProblem::Changed), _) => "File changed. Attach it again.".into(),
        (None | Some(FileProblem::Busy | FileProblem::NotConnected), _)
            if !connected && !parcel.sending() =>
        {
            "Offline. Remove file to queue text.".into()
        }
        (Some(problem), _) => file_problem(problem).into(),
        (None, Some(size)) => bytes(size, size),
        (None, None) => "Checking file…".into(),
    };
    (start.into(), end.into(), detail)
}

/// Choose a single decimal unit from the total so progress and file size use the same scale.
fn bytes(size: u64, whole: u64) -> String {
    // Switch to MB before rounding would display 1000 KB.
    let (unit, name) = match whole {
        0..1_000 => return format!("{size} {}", if whole == 1 { "byte" } else { "bytes" }),
        1_000..999_500 => (1_000, "KB"),
        _ => (1_000_000, "MB"),
    };
    let tenths = |n: u64| (n * 10 + unit / 2) / unit;
    if tenths(whole) < 100 {
        let tenths = tenths(size);
        format!("{}.{} {name}", tenths / 10, tenths % 10)
    } else {
        format!("{} {name}", (size + unit / 2) / unit)
    }
}

// Describe the interrupted transfer independently of the current connection state.
fn transfer_outcome(problem: FileProblem, video: bool) -> &'static str {
    match problem {
        FileProblem::NotConnected => "The connection ended.",
        // Nothing was kept, so the friend has to offer the file again.
        FileProblem::Preview if video => {
            "The video can't be shown. If it's sent again, you can save it."
        }
        FileProblem::Preview => "The picture can't be shown. If it's sent again, you can save it.",
        other => file_problem(other),
    }
}

fn file_problem(problem: FileProblem) -> &'static str {
    match problem {
        FileProblem::NotConnected => "There is no connection.",
        FileProblem::Busy => "Another file is still on its way.",
        FileProblem::NotAFile => "Only single files can be sent.",
        FileProblem::Elsewhere => "Choose a file on a local fixed drive.",
        FileProblem::InvalidName => "Please rename it. Some computers don't allow this name.",
        FileProblem::TooLarge => "A file can have up to 100 MB.",
        FileProblem::Read => "The file can't be read, or it has changed.",
        FileProblem::Changed => "The file has changed.",
        FileProblem::Folder => "It can't be saved in this folder.",
        FileProblem::Full => "The disk is full.",
        FileProblem::PictureStorage => "Media storage is full. You can still save this file.",
        FileProblem::Write => "The file couldn't be saved.",
        FileProblem::Leftover => "An unfinished file is still in your folder.",
        FileProblem::History => "The chat couldn't be saved.",
        FileProblem::Preview => "The picture can't be shown.",
    }
}

/// Group consecutive messages by sender within each day.
pub fn roll(lines: &mut [Line], me: &str, friend: &str, compact: bool) {
    // A day separator, an unreadable row or an answer breaks the sender group.
    let mut last = None;
    for (i, line) in lines.iter_mut().enumerate() {
        if line.kind == "day" || line.kind == "lost" {
            last = None;
            line.space = if i == 0 { 6.0 } else { 12.0 };
            continue;
        }
        line.name = if line.mine { me } else { friend }.into();
        // The line of an answer leads to the picture of its writer.
        let answers = !compact && !line.quote.is_empty();
        line.first |= answers || last != Some(line.mine);
        line.space = match (line.first, compact) {
            (true, false) => 12.0,
            (true, true) => 7.0,
            (false, false) => 2.0,
            (false, true) => 0.0,
        };
        last = Some(line.mine);
    }
}

/// Search snippet context on either side of the match start, measured in characters.
const BEFORE: usize = 24;
const AFTER: usize = 300;

/// Build a single-line snippet around the first match. `wanted` is already lowercase.
fn part(text: &str, wanted: &str) -> String {
    let place = match_start(text, wanted).unwrap_or(0);
    let near = place <= 2 * BEFORE;
    let start = if near { 0 } else { place - BEFORE };
    let shown = text.chars().skip(start).take(place - start + AFTER);
    let mut part: String = shown
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    if start > 0 {
        part.insert(0, '…');
    }
    if text.chars().nth(place + AFTER).is_some() {
        part.push('…');
    }
    part
}

/// Name and picture number of one side of a conversation.
pub type Side<'a> = (&'a str, i32);

pub fn hits(
    search: &Search,
    me: Side<'_>,
    friend: Side<'_>,
    now: i64,
    zone: &impl TimeZone,
) -> Vec<Hit> {
    let now = Moment::new(zone, now);
    let wanted = search.text.to_lowercase();
    let hit = |row: &Row| {
        let ((name, face), text) = match &row.body {
            Body::Mine(text, _) => (me, text),
            Body::Theirs(text) => (friend, text),
            Body::File { .. } | Body::Unreadable => return None,
        };
        let at = row.at.and_then(|at| Moment::new(zone, at));
        let time = at.map(|at| format!("{}, {}", at.day(now), at.time()));
        Some(Hit {
            name: name.into(),
            initial: initial(name).into(),
            face,
            time: time.unwrap_or_default().into(),
            part: part(text, &wanted).into(),
            whole: text.as_str().into(),
        })
    };
    search.rows.iter().filter_map(hit).collect()
}

pub fn search_note(search: &Search) -> String {
    match search.state {
        Finding::TooLong => "This text is too long to look for.".into(),
        Finding::Failed(Problem::StorageBusy) => {
            "History is busy. Please try your search again.".into()
        }
        Finding::Failed(problem) => why(problem).into(),
        Finding::Waiting => "Searching".into(),
        Finding::Idle => String::new(),
        Finding::Done => {
            let count = search.rows.len();
            let found = match (count, search.more) {
                (0, _) => "Nothing found".into(),
                (_, true) => format!("The newest {count} messages with this text"),
                (_, false) => String::new(),
            };
            match (found.is_empty(), search.incomplete) {
                (_, false) => found,
                (true, true) => UNREAD.into(),
                (false, true) => format!("{found}. {UNREAD}"),
            }
        }
    }
}

/// Unreadable records can make the result set incomplete.
const UNREAD: &str = "Some messages couldn't be read.";

/// Both inputs are Unix seconds. An expired invitation has no remaining lifetime.
pub fn expires(at: i64, now: i64) -> Option<String> {
    let left = at.saturating_sub(now);
    (left > 0).then(|| format!("Expires in {}:{:02}", left / 60, left % 60))
}

pub fn asked(at: i64, zone: &impl TimeZone) -> String {
    Moment::new(zone, at).map_or("Used your code".into(), |at| {
        format!("Used your code at {}", at.time())
    })
}

fn why(problem: Problem) -> &'static str {
    match problem {
        Problem::NotConnected => "There is no connection.",
        Problem::OutboxFull => "The queue is full. Wait for a message to be delivered.",
        Problem::Empty => "Enter some text first.",
        Problem::TooLong => "The text is too long. Please split it.",
        Problem::DiskFull => "The disk is full.",
        Problem::StorageBusy => "Saving takes longer than usual. Please try again.",
        Problem::StorageUnavailable => "The files with your messages can't be reached.",
        Problem::KeysUnavailable => {
            "The key for your messages can't be reached. Unlock your computer's password store."
        }
        Problem::OlderHistory => {
            "An older version of Damson saved them, and this one can't read them."
        }
        Problem::NewerHistory => "A newer version of Damson saved them. Please update.",
        Problem::IncompleteHistory => "Some of the files with your messages are missing.",
        Problem::DamagedRecord => "The saved message is damaged, so it won't be sent.",
    }
}

/// Conversation notice and optional recovery action above the editor.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Notice {
    pub headline: &'static str,
    pub detail: String,
    pub action: &'static str,
}

pub const GO_ONLINE: &str = "Go Online";
pub const TRY_NOW: &str = "Try Now";
pub const ADD_FRIEND: &str = "Add Friend";
pub const UNBLOCK: &str = "Unblock";
pub const MUTE: &str = "Mute Notifications";
pub const UNMUTE: &str = "Unmute Notifications";
pub const KEEP_ON_TOP: &str = "Keep on Top";
pub const ONLINE_ALERT: &str = "Tell me when they connect";

/// Prioritize pending decisions over general connectivity notices.
pub fn notice(broken: bool, connection: Connection, chat: &Chat, talk: &Talk) -> Notice {
    let say = |headline, detail: &str, action| Notice {
        headline,
        detail: detail.into(),
        action,
    };
    if broken {
        return say(
            "Damson has to be restarted",
            "Saved messages are safe. Copy the text you haven't sent.",
            "",
        );
    }
    if talk.checking() {
        let detail = if talk.missed_message() {
            "Incoming message unconfirmed. Checking your draft."
        } else {
            "Damson is making sure that your message was saved. You can keep writing."
        };
        return say("Checking", detail, "");
    }
    let trouble = match chat.bond {
        Bond::Friend => talk.trouble(),
        Bond::Removed | Bond::Blocked => talk.stored_trouble(),
    };
    match trouble {
        Some(Trouble::Sending(problem)) => {
            let detail = if talk.missed_message() {
                format!("Incoming message unconfirmed. {}", why(problem))
            } else {
                format!("{} Your text is still here.", why(problem))
            };
            return say("Not sent", &detail, "");
        }
        Some(Trouble::Reacting(problem)) => {
            let detail = match problem {
                Problem::OutboxFull => "Too many are waiting to be sent.",
                Problem::DamagedRecord => "The saved smileys are damaged.",
                Problem::NotConnected => "You have to pair again first.",
                _ => why(problem),
            };
            return say("Your smiley isn't saved", detail, "");
        }
        Some(Trouble::Outbox(problem)) => {
            let detail = match problem {
                Problem::DamagedRecord => "A queued text can't be read.",
                Problem::StorageBusy => "Storage is busy. Retrying.",
                _ => why(problem),
            };
            let action = if connection == Connection::Offline {
                GO_ONLINE
            } else {
                TRY_NOW
            };
            return say("Delivery paused", detail, action);
        }
        Some(Trouble::Receiving(problem)) => {
            let headline = "A message can't be received";
            let detail = format!("{} It isn't confirmed to {}.", why(problem), chat.name);
            return say(headline, &detail, "");
        }
        Some(Trouble::Keeping(problem)) => {
            let detail = match problem {
                Problem::StorageBusy => "Damson will try again when you type.".to_owned(),
                _ => format!("{} Copy your text before quitting.", why(problem)),
            };
            return say("Your text isn't saved", &detail, "");
        }
        Some(Trouble::Lost(problem)) => {
            let detail = match problem {
                Problem::DamagedRecord => "The saved draft is damaged.",
                Problem::StorageBusy => "Storage is busy. Reopen Damson to try again.",
                _ => why(problem),
            };
            return say("Your unsent text can't be read", detail, "");
        }
        // Prioritize history errors in read-only conversations.
        Some(Trouble::History(problem)) if chat.bond != Bond::Friend => {
            return say("Messages can't be shown", why(problem), "");
        }
        _ => {}
    }
    match chat.bond {
        Bond::Friend => {}
        Bond::Removed => {
            let detail = "You need a new code to become friends again.";
            return say("You removed this friend", detail, ADD_FRIEND);
        }
        Bond::Blocked => {
            return say(
                "You blocked this person",
                "They can't write to you.",
                UNBLOCK,
            );
        }
    }
    // Going online cannot repair the record, so this comes before the
    // connection notices.
    if chat.route.needs_pairing() {
        let cause = if chat.route == Route::Damaged {
            "The saved connection is damaged."
        } else {
            "There is no saved connection."
        };
        return say(
            cause,
            "Pair again. Queued messages won't be sent.",
            ADD_FRIEND,
        );
    }
    if chat.route == Route::ClockBehind && connection == Connection::Online {
        return say(
            "Check your date and time",
            "Damson will retry every minute.",
            "",
        );
    }
    if chat.route == Route::Unavailable && connection == Connection::Online {
        return say(
            "Can't read or save the connection",
            "Damson will retry automatically.",
            "",
        );
    }
    if connection == Connection::Offline {
        return say("You are offline", "Texts stay queued.", GO_ONLINE);
    }
    match trouble {
        Some(Trouble::History(problem)) => say("Messages can't be shown", why(problem), ""),
        _ => Notice::default(),
    }
}

/// Operations requiring a live session are disabled during contact removal.
pub fn reachable(broken: bool, connection: Connection, chat: &Chat, talk: &Talk) -> bool {
    let there = connection == Connection::Online && state(chat) != "offline";
    !broken && there && !talk.parting()
}

/// Neither a new text nor a queued one could reach this contact.
pub fn read_only(chat: &Chat) -> bool {
    chat.bond != Bond::Friend || chat.route.needs_pairing()
}

/// Texts can wait in the local outbox. Attachments need a live connection.
pub fn ready(broken: bool, connection: Connection, chat: &Chat, talk: &Talk) -> bool {
    !broken
        && !read_only(chat)
        && !talk.parting()
        && !talk.saving()
        && (talk.paused.is_none() || talk.parcel.is_some())
        && talk
            .parcel
            .as_ref()
            .is_none_or(|file| file.ready() && reachable(broken, connection, chat, talk))
}

pub fn chat_id(id: ChatId) -> String {
    format!("c{}", id.0)
}

/// Encode both direction and sequence so simultaneous call IDs remain distinct.
pub fn call_id(id: CallId) -> String {
    match id {
        CallId::Mine(ticket) => format!("m{}", ticket.0),
        CallId::Theirs(id) => format!("t{id}"),
    }
}

/// Report unresolved shutdown even when mute or deafen is enabled.
/// A potentially active microphone takes precedence over playback errors.
fn unclosed(call: &Call) -> Option<&'static str> {
    match (call.mic, call.speaker) {
        (Device::Stuck, _) => Some("Mic may be on"),
        (Device::Stopping, _) if call.slow => Some("Closing the mic"),
        (_, Device::Stuck) => Some("Sound may be on"),
        _ => None,
    }
}

/// Report faults only for audio paths the user has enabled.
fn trouble(call: &Call) -> Option<&'static str> {
    use Device::{Denied, Missing, Restricted};
    let voice = call.voice();
    let quiet = !voice.deaf && matches!(call.speaker, Denied | Restricted | Missing);
    let mic = match call.mic {
        _ if voice.muted || voice.deaf => None,
        // Prioritize microphone permission prompts over playback failures.
        #[cfg(any(test, target_os = "macos"))]
        Device::Asking => Some("Mic needs your OK"),
        Denied => Some("No mic access"),
        Restricted => Some("Mic is blocked"),
        Missing if quiet => Some("No mic or sound"),
        Missing => Some("Mic not working"),
        _ => None,
    };
    mic.or(quiet.then_some("No sound"))
}

/// What push to talk currently does in a call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TalkKey {
    Ready,
    /// The current call has a confirmed key press.
    Held,
    /// Voice transmission is blocked until the shortcut works.
    Failed,
}

/// The call shows the shortcut state. Settings explains registration failures.
fn talk_key((keys, state): (&Chord, TalkKey)) -> String {
    match state {
        TalkKey::Ready => format!("Hold {} to talk", keys.label()),
        TalkKey::Held => "Talk key held".into(),
        TalkKey::Failed => "Key unavailable".into(),
    }
}

/// What the user shares. The screen of the friend has its own tile instead.
/// Mute and Deafen don't stop system audio, so the text has to say that it
/// continues.
fn sharing(local: Casting, voice: Voice) -> Option<&'static str> {
    match local {
        Casting::Off => None,
        Casting::Choosing => Some("Choose what to share"),
        Casting::Live { audio: true, .. } if voice.muted || voice.deaf => {
            Some("System audio still on")
        }
        Casting::Live {
            audio: true,
            viewer: true,
        } => Some("Friend is watching, with audio"),
        Casting::Live { viewer: true, .. } => Some("Friend is watching"),
        Casting::Live { audio: true, .. } => Some("Sharing with audio"),
        Casting::Live { .. } => Some("Sharing screen"),
        Casting::Failed => Some("Couldn't share the screen"),
    }
}

/// Derive call controls from the current phase and the contact's redial eligibility.
/// `talk` is present while push to talk is on.
pub fn call(call: &Call, chat: &Chat, again: bool, talk: Option<(&Chord, TalkKey)>) -> CallItem {
    use CallPhase::{Calling, Connecting, Ringing, Talking};
    let (stage, doing) = match call.stage {
        Stage::Live(Calling) => ("calling", "Waiting for an answer"),
        Stage::Live(Ringing) => ("asks", "is calling"),
        Stage::Live(Connecting) => ("starting", "Connecting"),
        Stage::Live(Talking) => ("on", "In a call"),
        Stage::Ending | Stage::Closing if call.incoming() => ("asks", "Ending"),
        Stage::Ending | Stage::Closing => ("ending", "Ending"),
        // Reuse the buttonless ending state until restart so a device warning cannot be dismissed.
        Stage::Over(why) => (
            if call.stuck() { "ending" } else { "over" },
            match why {
                CallEnd::Mine | CallEnd::Theirs => "Call ended",
                CallEnd::Missed => "Missed call",
                CallEnd::Declined => "Can't talk now",
                CallEnd::NoAnswer => "No answer",
                CallEnd::Crossed => "You called each other",
                CallEnd::AudioBusy => "Audio still closing",
                CallEnd::NotConnected => "Not connected",
                CallEnd::Lost => "Connection lost",
                // Treat an unconfirmed microphone shutdown as potentially active capture.
                CallEnd::DeviceStuck
                    if call.speaker == Device::Stuck && call.mic == Device::Off =>
                {
                    "Sound may be on. Restart Damson"
                }
                CallEnd::DeviceStuck => "Mic may be on. Restart Damson",
            },
        ),
    };
    let wrong = match call.stage {
        Stage::Live(Talking) => unclosed(call).or(trouble(call)),
        Stage::Live(_) | Stage::Ending | Stage::Closing => unclosed(call),
        Stage::Over(_) => None,
    };
    let voice = call.voice();
    let open = stage == "on" && wrong.is_none() && !voice.muted && !voice.deaf;
    let talk = talk.filter(|_| open);
    let failed = talk.is_some_and(|(_, state)| state == TalkKey::Failed);
    let screens = call.sharing();
    let speaking = call.speaking();
    let audio = talk.map(talk_key).or(wrong.map(Into::into));
    // A fault stays in front, where a narrow strip can't cut it off.
    let mut parts = [sharing(screens.local, voice).map(String::from), audio];
    if failed || wrong.is_some() {
        parts.reverse();
    }
    let parts: Vec<_> = parts.into_iter().flatten().collect();
    let offer = match screens.remote {
        None => "",
        Some(_) if screens.watching => "watching",
        Some(_) if screens.view_failed => "failed",
        Some(_) => "offered",
    };
    let doing = if parts.is_empty() {
        doing.into()
    } else {
        parts.join(" · ")
    };
    let brief = if parts.is_empty() && offer == "offered" {
        "Shares a screen".into()
    } else {
        doing.clone()
    };
    let silent = failed
        || wrong.is_some()
        || screens.local == Casting::Failed
        || matches!(call.stage, Stage::Ending | Stage::Closing | Stage::Over(_));
    CallItem {
        id: call_id(call.id).into(),
        chat: chat_id(chat.id).into(),
        name: chat.name.as_str().into(),
        initial: initial(&chat.name).into(),
        face: chat.face,
        state: state(chat).into(),
        stage: stage.into(),
        doing: doing.into(),
        silent,
        ready: call.ready && !matches!(call.stage, Stage::Ending | Stage::Closing),
        again,
        muted: voice.muted,
        deaf: voice.deaf,
        speaks: speaking.friend,
        i_speak: speaking.mine,
        brief: brief.into(),
        can_share: screens.available,
        share: match screens.local {
            Casting::Off => "",
            Casting::Choosing | Casting::Live { .. } => "on",
            Casting::Failed => "failed",
        }
        .into(),
        share_audio: matches!(screens.local, Casting::Live { audio: true, .. }),
        offer: offer.into(),
        offer_audio: screens.remote.is_some_and(|o| o.audio),
    }
}

pub fn connection(connection: Connection) -> &'static str {
    match connection {
        Connection::Offline => "Offline",
        Connection::Online => "Online",
    }
}

pub fn profile_problem(problem: ProfileProblem) -> &'static str {
    match problem {
        ProfileProblem::InUse => "This profile is open in another Damson window.",
        ProfileProblem::InvalidKeybindings => "Check the selected key combinations.",
        ProfileProblem::NameNotValid => {
            "This name can't be used. It can have up to 32 characters, and no invisible ones."
        }
        ProfileProblem::DiskFull => "The disk is full.",
        ProfileProblem::StorageUnavailable => "The files of this profile can't be reached.",
        ProfileProblem::KeysUnavailable => "Damson couldn't access the key for this profile.",
        ProfileProblem::OlderHistory => {
            "An older version of Damson saved this profile, and this one can't read it."
        }
        ProfileProblem::NewerHistory => {
            "A newer version of Damson saved this profile. Please update."
        }
        ProfileProblem::IncompleteHistory => "Some of the files of this profile are missing.",
    }
}

pub fn status_problem(problem: StatusProblem) -> String {
    match problem {
        StatusProblem::Invalid => {
            "Use one line of up to 128 characters. Remove any unsupported formatting.".into()
        }
        StatusProblem::Storage(why) => {
            format!(
                "Damson couldn't confirm that your bio was saved. {}",
                profile_problem(why)
            )
        }
    }
}

/// Row of the Keybindings page.
pub fn shortcut(
    action: Action,
    chord: Option<&Chord>,
    waiting: bool,
    note: Option<Refusal>,
) -> ShortcutItem {
    ShortcutItem {
        id: action.number().into(),
        name: action_name(action).into(),
        keys: chord.map(Chord::label).unwrap_or_default().into(),
        waiting,
        note: note.map(refusal).unwrap_or_default().into(),
        movable: !waiting && matches!(note, Some(Refusal::Used(_))),
    }
}

/// Use the names of the matching buttons where they exist.
fn action_name(action: Action) -> &'static str {
    match action {
        Action::SearchChat => "Search this chat",
        Action::FindChat => "Find a chat",
        Action::AddFriend => "Add Friend",
        Action::Settings => "Settings",
        Action::PreviousChat => "Previous chat",
        Action::NextChat => "Next chat",
        Action::Mute => "Mute",
        Action::Deafen => "Deafen",
        Action::GlobalMute => "Mute anywhere",
        Action::GlobalDeafen => "Deafen anywhere",
        Action::PushToTalk => "Push to Talk",
    }
}

fn refusal(why: Refusal) -> String {
    match why {
        Refusal::Edits if cfg!(target_os = "macos") => {
            "Add Cmd or Ctrl, or use a function key.".into()
        }
        Refusal::Edits => "Add Ctrl or Alt, or use a function key.".into(),
        Refusal::Reserved => "Text fields or the system already use these keys.".into(),
        Refusal::Unsupported => "This key can't be used in a shortcut.".into(),
        Refusal::Used(other) => format!("Already used for {}.", action_name(other)),
        Refusal::Taken => "The system or another program uses these keys.".into(),
    }
}

pub fn keys_not_saved(problem: ProfileProblem) -> String {
    format!("Your shortcuts aren't saved. {}", profile_problem(problem))
}

pub fn not_saved(problem: ProfileProblem) -> String {
    format!("This look isn't saved. {}", profile_problem(problem))
}

pub fn request_status(known: RequestMatch, connected: bool) -> &'static str {
    match known {
        RequestMatch::SameKey(_) if connected => "Already connected",
        RequestMatch::SameKey(_) => "Wants to pair again",
        _ => "Wants to be friends",
    }
}

/// Explain how the request relates to known contacts and competing requests.
/// A shared display name alone cannot establish identity.
pub fn advice(known: RequestMatch, name: &str, rival: bool, connected: bool) -> String {
    match known {
        RequestMatch::New | RequestMatch::SameName if rival => format!(
            "More than one request uses the name {name}. Somebody else may have your code. Decline \
             them all and send your friend a new code another way."
        ),
        RequestMatch::New => "Accept only if you know who this is. You can chat as soon as both \
                              sides have saved the friendship."
            .into(),
        RequestMatch::SameName => format!(
            "You already have a friend called {name}, but this is a different profile. Somebody \
             else may be using the name. Ask your friend in a call or in person before you accept."
        ),
        RequestMatch::SameKey(_) if connected => "You can keep chatting without another code. \
            You can decline this request or leave it pending until the chat disconnects."
            .into(),
        RequestMatch::SameKey(_) => format!(
            "You are already friends with {name}. Pairing again keeps your history, but stops \
             retries for queued messages. You'll both need to verify again."
        ),
        RequestMatch::Returning => format!(
            "This is {name}, who you removed. If you accept, your chat goes on where it ended, \
             and you both have to verify each other again."
        ),
    }
}

/// Flag an unverified contact whose display name matches another contact.
pub fn namesake(name: &str) -> Notice {
    Notice {
        headline: "Two friends have the same name",
        detail: format!("Verify {name} in the profile, so you know who this is."),
        action: "",
    }
}

/// Build the confirmation prompt for removing or blocking a contact.
pub fn parting(change: &Management, chat: &Chat) -> Option<(String, &'static str, &'static str)> {
    let name = &chat.name;
    match (change, chat.bond) {
        (Management::Remove, _) => Some((
            format!("Remove {name}?"),
            "They aren't told. You need a new code to become friends again. The messages stay on \
             this computer.",
            "Remove",
        )),
        (Management::Block, Bond::Friend) => Some((
            format!("Block {name}?"),
            "Until you unblock it in the settings under Privacy, this profile can't write to you \
             or ask to be friends again. They aren't told, but they could ask you with another \
             profile. The messages stay on this computer.",
            "Block",
        )),
        (Management::Block, _) => Some((
            format!("Block {name}?"),
            "Until you unblock it in the settings under Privacy, you won't get requests from this \
             profile. They aren't told, but they could ask you with another profile.",
            "Block",
        )),
        _ => None,
    }
}

pub fn manage_problem(problem: ManageProblem) -> &'static str {
    match problem {
        ManageProblem::NameNotValid => profile_problem(ProfileProblem::NameNotValid),
        ManageProblem::NoteNotValid => "A note can have up to 256 characters.",
        ManageProblem::NotAllowed => "This isn't possible anymore.",
        ManageProblem::DurabilityUnknown => {
            "The change works now, but it isn't certain that it was saved. Check it again after \
             you restart Damson."
        }
        ManageProblem::Storage(problem) => why(problem),
    }
}

pub fn unmanaged(change: &Management, problem: ManageProblem, chat: &Chat) -> (String, String) {
    let why = manage_problem(problem);
    if problem == ManageProblem::DurabilityUnknown {
        return ("This change may not be saved".into(), why.into());
    }
    let name = &chat.name;
    let stays = format!("{why} Nothing has changed, so they can still reach you.");
    match change {
        Management::Rename(_) => ("The nickname isn't saved".into(), why.into()),
        Management::Remove => (format!("{name} isn't removed"), stays),
        Management::Block => (format!("{name} isn't blocked"), stays),
        Management::Unblock => (format!("{name} is still blocked"), why.into()),
        Management::Mute(true) => (format!("{name} isn't muted"), why.into()),
        Management::Mute(false) => (format!("{name} is still muted"), why.into()),
        Management::Favorite(true) => (format!("{name} isn't kept on top"), why.into()),
        Management::Favorite(false) => (format!("{name} is still kept on top"), why.into()),
        Management::OnlineAlert(_) => ("This choice isn't saved".into(), why.into()),
        Management::Note(_) => (format!("The note about {name} isn't saved"), why.into()),
    }
}

/// Build the rows for contacts that one or both sides have yet to confirm.
/// Name comparisons only point out ambiguity. They never identify a contact.
pub fn unfinished(talks: &Talks) -> Vec<UnfinishedItem> {
    let shown = |person: &Unfinished| {
        let same = |name: &str| same_name(name, &person.name);
        let trying = talks.is_resuming(person);
        let news = match person.state {
            _ if trying => "",
            Resume::Ready(_) | Resume::Trying => "",
            Resume::Failed(_) => "Couldn't connect.",
            Resume::Unavailable(_) => "Storage error.",
            Resume::ClockBehind(_) => "Check date and time.",
            Resume::Lost => "Use a new code.",
        };
        let shared = if talks.chats.iter().any(|c| same(&c.name)) {
            "This name is also in your list."
        } else if talks.unfinished.iter().filter(|p| same(&p.name)).count() > 1 {
            "This name is here more than once."
        } else {
            ""
        };
        UnfinishedItem {
            id: person.id.to_string().into(),
            name: person.name.as_str().into(),
            initial: initial(&person.name).into(),
            note: news.into(),
            name_warning: shared.into(),
            trying,
            lost: person.state == Resume::Lost,
        }
    };
    talks.unfinished.iter().map(shown).collect()
}

/// Offer another attempt only if a row has one. Each lost row already asks for a new code.
pub fn unfinished_advice(people: &[UnfinishedItem]) -> &'static str {
    if people.is_empty() {
        ""
    } else if people.iter().all(|p| p.lost) {
        "Pairing was interrupted and can't be continued."
    } else {
        "Pairing was interrupted. Try again while your friend is online. If you both see this, \
         click Try Again at the same time. If that fails, use a new code."
    }
}

pub fn no_code(problem: Problem) -> String {
    match problem {
        Problem::NotConnected => "Damson couldn't create a code. Try again.".into(),
        problem => format!("There is no code. {}", why(problem)),
    }
}

pub fn contact_limit(limit: Option<usize>) -> String {
    match limit {
        Some(limit) => format!(
            "This profile has reached its limit of {limit} contacts. Removed and blocked contacts \
             and unfinished pairings still count. Only saved contacts can pair again."
        ),
        None => String::new(),
    }
}

/// Explain why adding a friend can't work right now. Empty while it can.
pub fn relays(relays: Relays) -> &'static str {
    match relays.last {
        None | Some(RelayStatus::Checking | RelayStatus::Ready) => "",
        Some(RelayStatus::Empty) => {
            "Damson needs two relay servers to create a code. Too few are available. Try again later."
        }
        Some(RelayStatus::Unavailable) => {
            "Damson couldn't get the list of relay servers from GitHub. Check your Internet \
             connection or try again later."
        }
        Some(RelayStatus::Unreachable) => {
            "Damson couldn't connect to the relay servers. Check your Internet connection or try \
             again later."
        }
    }
}

pub fn joining(joining: Joining) -> &'static str {
    match joining {
        Joining::Idle => "",
        Joining::Looking(_) => "Looking for your friend. This can take a moment.",
        Joining::Asked(_) => "Request sent. Waiting for your friend to accept it.",
        Joining::Stopping(_) => "Canceling the request.",
        Joining::Failed(CodeProblem::NotValid) => {
            "This isn't a complete code. Copy it again, with nothing before or after it."
        }
        Joining::Failed(CodeProblem::NotFound) => {
            "Nobody answers this code. Your friend may be offline, or the code has expired or was \
             used. Ask for a new one."
        }
        Joining::Failed(CodeProblem::NotConnected) => {
            "There is no connection. Try again when you are online."
        }
        Joining::Failed(CodeProblem::AlreadyConnected) => {
            "Damson kept your existing connection to this friend."
        }
        Joining::Failed(CodeProblem::Stopped) => "The request was canceled.",
        Joining::Failed(CodeProblem::Declined) => "Your request was declined.",
        Joining::Failed(CodeProblem::Blocked) => {
            "This code is from somebody you blocked. Unblock them in the settings under Privacy \
             first, then ask for a new code."
        }
        Joining::Failed(CodeProblem::ContactLimit) => {
            "This profile has reached its contact limit. Your friend's code has been used."
        }
        Joining::Failed(CodeProblem::Pending) => "Try again under Not friends yet.",
        Joining::Failed(CodeProblem::Uncertain) => {
            "It isn't certain that both sides saved the friendship. If your friend doesn't \
             appear in your list, ask for a new code."
        }
    }
}

/// Explain why approval did not establish a confirmed friendship.
pub fn unmade(name: &str, how: Answered) -> String {
    match how {
        Answered::Accepted(_)
        | Answered::Declined
        | Answered::AlreadyConnected
        | Answered::Pending => String::new(),
        Answered::Gone => format!(
            "The request from {name} had ended or changed before you accepted it, so nothing was \
             saved. If the bell still shows it, open it again. If not, they can ask again while \
             your code works."
        ),
        Answered::ContactLimit => {
            format!("Couldn't add {name}. This profile has reached its contact limit.")
        }
        Answered::Uncertain => format!(
            "It isn't certain that you and {name} both saved the friendship. If they don't appear \
             in your list, send them a new code."
        ),
    }
}

/// Distinguish an actual mismatch from a failure to persist the verification result.
pub fn compared(compared: Compared, name: &str) -> String {
    match compared {
        Compared::Idle => String::new(),
        Compared::Incomplete => {
            format!("Enter all 64 characters that {name} reads to you: digits and letters to F.")
        }
        Compared::Own => {
            format!("These are your own characters. Enter the ones that {name} reads to you.")
        }
        Compared::Waiting => "Comparing".into(),
        Compared::Different => format!(
            "They don't match. Compare them again. If they still differ, somebody else may be in \
             between you and {name}, so don't trust this chat."
        ),
        Compared::NotSaved(problem) => {
            format!(
                "{} The result isn't saved, so compare again later.",
                why(problem)
            )
        }
    }
}

/// Group codes and comparison values for verbal verification.
pub fn grouped(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 5 / 4);
    for (i, letter) in text.chars().enumerate() {
        if i > 0 && i % 4 == 0 {
            out.push(' ');
        }
        out.push(letter);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::Calls;
    use crate::link::{
        Ask, CallState, Playing, Request, RequestId, ScreenOffer, Sharing, Speaking, Tell, Ticket,
    };
    use crate::media::Need;
    use crate::talks::selected;

    const NOW: i64 = 1_798_145_400;

    fn rows(list: &[(i64, Body)]) -> Vec<Row> {
        let row = |(i, (at, body)): (usize, &(i64, Body))| Row {
            id: RowId(i as u64),
            at: Some(NOW + at),
            quote: None,
            reactions: Default::default(),
            body: body.clone(),
        };
        list.iter().enumerate().map(row).collect()
    }

    fn theirs() -> Body {
        Body::Theirs("a".into())
    }

    const CALL: CallId = CallId::Theirs(1);
    const OPEN: Voice = Voice {
        muted: false,
        deaf: false,
    };
    const MUTED: Voice = Voice {
        muted: true,
        ..OPEN
    };
    const DEAF: Voice = Voice { deaf: true, ..OPEN };

    /// Construct an active call with worker-confirmed settings and device reports.
    fn talking(voice: Voice, mic: Device, speaker: Device) -> Calls {
        let state = |voice| CallState {
            id: CALL,
            chat: ChatId(1),
            phase: CallPhase::Talking,
            voice,
        };
        let mut calls = Calls::default();
        calls.hear(state(OPEN));
        if voice.muted {
            assert!(calls.mute(CALL).is_some());
        }
        if voice.deaf {
            assert!(calls.deafen(CALL).is_some());
        }
        calls.hear(state(voice));
        calls.hear_sound(CALL, mic, speaker);
        calls
    }

    fn strip(calls: &Calls) -> CallItem {
        let chat = chat(1, "Juno", Presence::Online, None);
        super::call(&calls.now.unwrap(), &chat, calls.free(), None)
    }

    #[test]
    fn the_strip_says_what_keeps_us_from_hearing_each_other() {
        use Device::{Asking, Denied, Missing, Off, On, Opening, Restricted, Stopping, Stuck};
        let fine = "In a call";
        for (voice, mic, speaker, doing) in [
            (OPEN, On, On, fine),
            (OPEN, Off, Off, fine),
            (OPEN, Opening, Opening, fine),
            (OPEN, Asking, On, "Mic needs your OK"),
            (OPEN, Denied, On, "No mic access"),
            (OPEN, Restricted, On, "Mic is blocked"),
            (OPEN, Missing, On, "Mic not working"),
            (OPEN, On, Missing, "No sound"),
            (OPEN, On, Denied, "No sound"),
            (OPEN, Missing, Missing, "No mic or sound"),
            // Permission prompts take precedence over a generic device error.
            (OPEN, Asking, Missing, "Mic needs your OK"),
            (OPEN, Denied, Missing, "No mic access"),
            // A deliberately disabled path should not trigger a fault notice.
            (MUTED, Asking, On, fine),
            (MUTED, Denied, On, fine),
            (MUTED, Missing, Missing, "No sound"),
            (DEAF, Restricted, Missing, fine),
            // A shutdown failure remains visible even when the path is disabled.
            (OPEN, Stuck, Missing, "Mic may be on"),
            (MUTED, Stuck, On, "Mic may be on"),
            (DEAF, Stuck, Stuck, "Mic may be on"),
            (DEAF, Off, Stuck, "Sound may be on"),
            (OPEN, Denied, Stuck, "Sound may be on"),
            // Avoid flashing a notice for a normal microphone shutdown.
            (MUTED, Stopping, On, fine),
            (DEAF, Off, Stopping, fine),
        ] {
            let item = strip(&talking(voice, mic, speaker));
            let case = format!("{voice:?} {mic:?} {speaker:?}");
            assert_eq!(item.doing, doing, "{case}");
            assert_eq!(item.silent, doing != fine, "{case}");
            assert_eq!((item.muted, item.deaf), (voice.muted, voice.deaf), "{case}");
            assert_eq!(item.stage, "on", "it stays a call that I can end, {case}");
        }
    }

    const NEED: Need = Need {
        play: true,
        width: 320,
    };

    /// A retained picture as the worker reports it, in the first conversation.
    fn retained(width: u32, height: u32) -> Vec<Line> {
        let name = FileName::new("coast.jpg").unwrap();
        let state = FileState::Retained { width, height };
        let mut line = file(false, &name, 1_400_000, &state);
        line.id = "7".into();
        vec![line]
    }

    #[test]
    fn a_retained_picture_reserves_its_final_space() {
        for (decoded, shown) in [
            ((640, 480), (320.0, 240.0)),
            ((100, 50), (100.0, 50.0)),
            ((320, 480), (160.0, 240.0)),
            ((640, 1), (320.0, LEAST)),
            ((0, 0), (LEAST, LEAST)),
            ((u32::MAX, u32::MAX), (240.0, 240.0)),
            ((1, u32::MAX), (LEAST, 240.0)),
        ] {
            let line = &retained(decoded.0, decoded.1)[0];
            assert_eq!((line.wide, line.high), shown, "{decoded:?}");
            assert_eq!(line.kind, "picture");
        }
    }

    fn video(width: u32, height: u32) -> Line {
        let name = FileName::new("coast.MP4").unwrap();
        let state = FileState::Retained { width, height };
        let mut line = file(false, &name, 1_400_000, &state);
        line.id = "7".into();
        line
    }

    #[test]
    fn a_video_has_room_for_its_controls() {
        assert!(!retained(640, 480)[0].clip);
        for (decoded, shown) in [
            ((640, 360), (320.0, 180.0)),
            ((270, 480), (136.0, 240.0)),
            ((640, 8), (320.0, 80.0)),
            ((2, 2), PLAYER),
        ] {
            let line = video(decoded.0, decoded.1);
            assert!(line.clip && line.kind == "picture");
            assert_eq!((line.wide, line.high), shown, "{decoded:?}");
        }
        // Only a stored copy plays.
        let name = FileName::new("coast.mp4").unwrap();
        assert!(!file(false, &name, 9, &FileState::Saved(None)).clip);
    }

    #[test]
    fn a_video_that_cannot_play_can_still_be_saved() {
        let (chat, row) = (ChatId(1), RowId(7));
        let mut previews = Previews::default();
        previews.open(Some(chat));
        let line = |previews: &Previews, clips: &Clips| {
            let mut lines = vec![video(64, 64)];
            kept(&mut lines, chat, previews, clips);
            lines.remove(0)
        };
        for (why, note) in [
            (
                FileProblem::Preview,
                "This video can't be played. You can still save it.",
            ),
            (
                FileProblem::Read,
                "The file can't be read, or it has changed.",
            ),
        ] {
            let failed = line(&previews, &Clips::failing(chat, row, why));
            assert!(failed.kind == "picture" && failed.kept && !failed.calm);
            assert_eq!(failed.note, note);
        }
        assert_eq!(line(&previews, &Clips::default()).note, "");
        // Without a first frame there is nothing to click.
        previews.want(chat, row, NEED, std::time::Instant::now());
        previews.next(std::time::Instant::now());
        previews.hear(chat, row, Err(FileProblem::Preview));
        for other in [Clips::default(), Clips::playing(chat, RowId(8))] {
            let hidden = line(&previews, &other);
            assert_eq!(hidden.kind, "file");
            assert_eq!(hidden.note, "The video can't be shown.");
        }
        let playing = line(&previews, &Clips::playing(chat, row));
        assert_eq!(
            (playing.kind.as_str(), playing.note.as_str()),
            ("picture", "")
        );
    }

    #[test]
    fn a_received_file_that_cannot_be_shown_is_named_by_its_type() {
        for (name, note) in [
            (
                "coast.mp4",
                "The video can't be shown. If it's sent again, you can save it.",
            ),
            (
                "COAST.MP4",
                "The video can't be shown. If it's sent again, you can save it.",
            ),
            (
                "coast.jpg",
                "The picture can't be shown. If it's sent again, you can save it.",
            ),
            (
                "coast.gif",
                "The picture can't be shown. If it's sent again, you can save it.",
            ),
        ] {
            let row = Row {
                id: RowId(7),
                at: None,
                quote: None,
                reactions: Default::default(),
                body: Body::File {
                    mine: false,
                    name: FileName::new(name).unwrap(),
                    size: 2_000_000,
                    state: FileState::Stopped(Some(FileProblem::Preview)),
                },
            };
            let line = lines(&[row], NOW, &chrono::Utc).remove(0);
            assert_eq!((line.kind.as_str(), line.note.as_str()), ("file", note));
            assert!(!line.clip, "nothing was kept to play");
        }
    }

    #[test]
    fn a_picture_that_fails_stays_a_file_that_can_be_saved() {
        let (chat, row) = (ChatId(1), RowId(7));
        let mut previews = Previews::default();
        previews.open(Some(chat));
        let line = |previews: &Previews| {
            let mut lines = retained(64, 64);
            kept(&mut lines, chat, previews, &Clips::default());
            lines.remove(0)
        };
        assert!(line(&previews).kind == "picture" && line(&previews).kept);
        previews.want(chat, row, NEED, std::time::Instant::now());
        previews.next(std::time::Instant::now());
        previews.hear(chat, row, Err(FileProblem::Preview));
        let failed = line(&previews);
        assert!(failed.kind == "file" && failed.kept && !failed.calm);
        assert_eq!(failed.note, "The picture can't be shown.");
        previews.export(chat, row);
        assert!(line(&previews).answered, "one copy at a time");
        previews.exported(chat, row, Err(FileProblem::Full));
        let full = line(&previews);
        assert!(full.elsewhere && !full.answered && !full.calm);
        previews.exported(chat, row, Ok("coast (2).jpg".into()));
        let saved = line(&previews);
        assert!(saved.calm && !saved.elsewhere);
        assert_eq!(saved.note, "Saved as coast (2).jpg");
    }

    #[test]
    fn a_row_shows_the_frame_it_asks_for() {
        let (chat, row) = (ChatId(1), RowId(7));
        let mut previews = Previews::default();
        previews.open(Some(chat));
        assert_eq!(shown(&previews, "7", 0), Shown::default());
        let frame = |delay_ms| crate::link::PictureFrame {
            delay_ms,
            rgba: vec![0; 4],
        };
        let picture = |delays: &[u32]| crate::link::Picture {
            width: 1,
            height: 1,
            frames: delays.iter().copied().map(frame).collect(),
        };
        previews.want(chat, row, NEED, std::time::Instant::now());
        previews.next(std::time::Instant::now());
        previews.hear(chat, row, Ok(picture(&[20, 30, 40])));
        let seen = |at| {
            let shown = shown(&previews, "7", at);
            (shown.moves, shown.delay, shown.next)
        };
        assert_eq!(
            [0, 1, 2].map(seen),
            [(true, 20, 1), (true, 30, 2), (true, 40, 0)]
        );
        assert_eq!([3, -1].map(seen), [(true, 20, 1); 2], "never out of range");
        assert_eq!(shown(&previews, "x", 0), Shown::default());
        // Without the other frames there is nothing to play.
        previews.want(
            chat,
            row,
            Need {
                play: false,
                ..NEED
            },
            std::time::Instant::now(),
        );
        let stopped = shown(&previews, "7", 2);
        assert_eq!((stopped.moves, stopped.delay, stopped.next), (true, 0, 0));
    }

    #[test]
    fn only_pictures_can_be_viewed_before_saving() {
        let offer = |name: &str, size| {
            let mut talks = Talks::default();
            talks.hear(Tell::FileOffer {
                chat: ChatId(1),
                offer: crate::link::OfferId(1),
                name: FileName::new(name).unwrap(),
                size,
            });
            offered(talks.talk(ChatId(1)).offer.as_ref().unwrap())
        };
        assert!(offer("coast.JPG", 5).view && offer("ball.gif", 5).view);
        assert!(!offer("notes.txt", 5).view && !offer("coast.jpg", 100_000_000).view);
    }

    #[test]
    fn push_to_talk_status_yields_to_mute_and_device_errors() {
        let keys = Chord::new(0, "F8");
        let doing = |calls: &Calls, state| {
            let chat = chat(1, "Juno", Presence::Online, None);
            let item = super::call(&calls.now.unwrap(), &chat, true, Some((&keys, state)));
            (item.doing.to_string(), item.silent)
        };
        let calls = talking(OPEN, Device::On, Device::On);
        for (state, text) in [
            (TalkKey::Ready, "Hold F8 to talk"),
            (TalkKey::Held, "Talk key held"),
            (TalkKey::Failed, "Key unavailable"),
        ] {
            let failed = state == TalkKey::Failed;
            assert_eq!(doing(&calls, state), (text.to_owned(), failed));
        }
        for (voice, mic, text) in [
            (MUTED, Device::On, "In a call"),
            (DEAF, Device::Off, "In a call"),
            (OPEN, Device::Denied, "No mic access"),
            (OPEN, Device::Stuck, "Mic may be on"),
        ] {
            let calls = talking(voice, mic, Device::On);
            assert_eq!(doing(&calls, TalkKey::Ready).0, text);
        }
        let mut calls = Calls::default();
        calls.start(CallId::Mine(Ticket(9)), ChatId(1));
        assert_eq!(doing(&calls, TalkKey::Ready).0, "Waiting for an answer");
    }

    fn sharing(local: Casting, remote: Option<ScreenOffer>) -> Sharing {
        Sharing {
            available: true,
            local,
            remote,
            ..Sharing::default()
        }
    }

    #[test]
    fn a_call_says_what_is_shared() {
        use Casting::{Choosing, Failed, Live, Off};
        let live = |audio, viewer| Live { audio, viewer };
        for (local, doing, share, audio) in [
            (Off, "In a call", "", false),
            (Choosing, "Choose what to share", "on", false),
            (live(false, false), "Sharing screen", "on", false),
            (live(true, false), "Sharing with audio", "on", true),
            (live(false, true), "Friend is watching", "on", false),
            (
                live(true, true),
                "Friend is watching, with audio",
                "on",
                true,
            ),
            (Failed, "Couldn't share the screen", "failed", false),
        ] {
            let mut calls = talking(OPEN, Device::On, Device::On);
            calls.hear_sharing(CALL, sharing(local, None));
            let item = strip(&calls);
            assert_eq!((item.doing.as_str(), item.brief.as_str()), (doing, doing));
            assert_eq!((item.share.as_str(), item.share_audio), (share, audio));
            assert_eq!(item.silent, local == Failed);
            // Nothing is shared once the call ends, whatever was reported.
            assert!(calls.end(CALL).is_some());
            assert_eq!(
                (strip(&calls).doing.as_str(), strip(&calls).share.as_str()),
                ("Ending", "")
            );
        }
    }

    #[test]
    fn shared_system_audio_stays_visible_after_mute_and_deafen() {
        for voice in [MUTED, DEAF] {
            for (audio, viewer, doing) in [
                (true, false, "System audio still on"),
                (true, true, "System audio still on"),
                (false, false, "Sharing screen"),
                (false, true, "Friend is watching"),
            ] {
                let mut calls = talking(voice, Device::Off, Device::On);
                calls.hear_sharing(CALL, sharing(Casting::Live { audio, viewer }, None));
                assert_eq!(strip(&calls).doing.as_str(), doing, "{voice:?}");
            }
        }
    }

    #[test]
    fn faults_come_before_sharing_and_push_to_talk_after_it() {
        let live = Casting::Live {
            audio: false,
            viewer: false,
        };
        let keys = Chord::new(0, "F8");
        for (mic, state, text) in [
            (
                Device::On,
                TalkKey::Ready,
                "Sharing screen · Hold F8 to talk",
            ),
            (
                Device::On,
                TalkKey::Failed,
                "Key unavailable · Sharing screen",
            ),
            (
                Device::Stuck,
                TalkKey::Ready,
                "Mic may be on · Sharing screen",
            ),
        ] {
            let mut calls = talking(OPEN, mic, Device::On);
            calls.hear_sharing(CALL, sharing(live, None));
            let chat = chat(1, "Juno", Presence::Online, None);
            let item = super::call(&calls.now.unwrap(), &chat, true, Some((&keys, state)));
            assert_eq!(item.doing, text);
        }
    }

    #[test]
    fn only_the_strip_mentions_an_offered_screen() {
        let offer = Some(ScreenOffer { id: 4, audio: true });
        let mut calls = talking(OPEN, Device::On, Device::On);
        let mut hear = |change: fn(&mut Sharing)| {
            let mut state = sharing(Casting::Off, offer);
            change(&mut state);
            calls.hear_sharing(CALL, state);
            let item = strip(&calls);
            assert!(item.offer_audio && item.doing == "In a call");
            (item.offer.to_string(), item.brief.to_string())
        };
        let said = |offer: &str, brief: &str| (offer.to_owned(), brief.to_owned());
        assert_eq!(hear(|_| ()), said("offered", "Shares a screen"));
        assert_eq!(hear(|s| s.watching = true), said("watching", "In a call"));
        assert_eq!(hear(|s| s.view_failed = true), said("failed", "In a call"));
    }

    /// The open conversation finds its call by comparing the two.
    #[test]
    fn a_call_names_its_conversation_like_the_list() {
        let mut calls = Calls::default();
        calls.start(CallId::Mine(Ticket(9)), ChatId(1));
        let friend = chat(1, "Juno", Presence::Online, None);
        assert_eq!(strip(&calls).chat, row(&friend).id);
        assert_ne!(strip(&calls).chat, strip(&calls).id);
    }

    #[test]
    fn a_declined_call_keeps_its_place_without_its_controls() {
        let (id, chat) = (CallId::Theirs(1), ChatId(1));
        let (phase, voice) = (CallPhase::Ringing, OPEN);
        let mut calls = Calls::default();
        calls.hear(CallState {
            id,
            chat,
            phase,
            voice,
        });
        calls.arm(id, Stage::Live(phase));
        let shown = |calls: &Calls| {
            let item = strip(calls);
            (item.stage.to_string(), item.doing.to_string(), item.ready)
        };
        assert_eq!(shown(&calls), ("asks".into(), "is calling".into(), true));
        assert!(calls.end(id).is_some());
        assert_eq!(shown(&calls), ("asks".into(), "Ending".into(), false));
    }

    #[test]
    fn a_microphone_that_closes_slowly_is_mentioned() {
        for voice in [OPEN, MUTED, DEAF] {
            let mut calls = talking(voice, Device::Stopping, Device::Stuck);
            calls.linger(CALL);
            assert_eq!(strip(&calls).doing, "Closing the mic", "{voice:?}");
            assert!(calls.end(CALL).is_some());
            let item = strip(&calls);
            assert_eq!(
                (item.stage.as_str(), item.doing.as_str()),
                ("ending", "Closing the mic")
            );
            calls.hear_sound(CALL, Device::Off, Device::Off);
            assert_eq!(strip(&calls).doing, "Ending");
        }
    }

    #[test]
    fn a_speaker_fault_survives_the_final_microphone_update() {
        let mut calls = talking(OPEN, Device::On, Device::Stuck);
        assert!(calls.closing(CALL));
        calls.hear_sound(CALL, Device::Stopping, Device::Stuck);
        assert_eq!(strip(&calls).doing, "Sound may be on");
        calls.hear_sound(CALL, Device::Off, Device::Stuck);
        assert!(calls.hear_end(CALL, CallEnd::DeviceStuck));
        assert_eq!(strip(&calls).doing, "Sound may be on. Restart Damson");
        assert!(!calls.free());
    }

    #[test]
    fn closing_after_remote_hangup_preserves_the_final_reason() {
        let mut calls = talking(OPEN, Device::On, Device::On);
        assert!(!calls.closing(CallId::Theirs(2)));
        assert!(calls.closing(CALL));
        assert!(!calls.closing(CALL));
        assert!(calls.end(CALL).is_none());
        assert!(calls.deafen(CALL).is_none());
        assert!(calls.mute(CALL).is_none());
        calls.hear(CallState {
            id: CALL,
            chat: ChatId(1),
            phase: CallPhase::Talking,
            voice: OPEN,
        });
        let item = strip(&calls);
        assert_eq!(item.stage, "ending");
        assert!(item.silent && !item.again);
        calls.hear_sound(CALL, Device::Stopping, Device::Off);
        calls.linger(CALL);
        assert_eq!(strip(&calls).doing, "Closing the mic");
        calls.hear_sound(CALL, Device::Off, Device::Off);
        assert!(calls.hear_end(CALL, CallEnd::Theirs));
        assert_eq!(strip(&calls).doing, "Call ended");
        assert!(!calls.closing(CALL));
    }

    #[test]
    fn local_hangup_during_shutdown_keeps_a_failed_stop_visible() {
        for failed in [false, true] {
            let mut calls = talking(OPEN, Device::On, Device::On);
            assert!(calls.end(CALL).is_some());
            assert!(!calls.closing(CALL));
            if failed {
                calls.hear_sound(CALL, Device::Stuck, Device::Off);
                assert!(calls.hear_end(CALL, CallEnd::DeviceStuck));
                assert!(!calls.free());
                assert_eq!(strip(&calls).doing, "Mic may be on. Restart Damson");
            } else {
                assert!(calls.hear_end(CALL, CallEnd::Theirs));
                assert!(calls.now.is_none());
            }
        }
    }

    #[test]
    fn only_a_running_call_shows_who_speaks() {
        let both = Speaking {
            mine: true,
            friend: true,
        };
        let shown = |calls: &Calls| {
            let item = strip(calls);
            (item.i_speak, item.speaks)
        };
        for (voice, seen) in [
            (OPEN, (true, true)),
            (MUTED, (false, true)),
            (DEAF, (false, false)),
        ] {
            let mut calls = talking(voice, Device::On, Device::On);
            assert_eq!(shown(&calls), (false, false));
            assert!(calls.hear_speaking(CALL, both));
            assert!(!calls.hear_speaking(CALL, both), "said once");
            assert_eq!(shown(&calls), seen);
            assert!(!calls.hear_speaking(CallId::Theirs(2), Speaking::default()));
            assert_eq!(shown(&calls), seen);
            assert!(calls.hear_end(CALL, CallEnd::Lost));
            assert_eq!(shown(&calls), (false, false));
        }
        // A mute shows at once, before the worker confirms it.
        let mut calls = talking(OPEN, Device::On, Device::On);
        calls.hear_speaking(CALL, both);
        assert!(calls.mute(CALL).is_some());
        assert_eq!(shown(&calls), (false, true));
    }

    #[test]
    fn a_pending_device_does_not_imply_a_disconnected_friend() {
        let mut calls = Calls::default();
        let call = CallId::Mine(crate::link::Ticket(7));
        calls.start(call, ChatId(1));
        assert!(calls.hear_end(call, CallEnd::AudioBusy));
        let item = strip(&calls);
        assert_eq!(item.doing, "Audio still closing");
        assert_eq!(item.stage, "over");
        assert!(item.silent);
    }

    #[test]
    fn a_stuck_device_leaves_a_warning_without_buttons() {
        let (mic, sound) = (
            "Mic may be on. Restart Damson",
            "Sound may be on. Restart Damson",
        );
        for (heard, doing) in [
            ((Device::Stuck, Device::Off), mic),
            ((Device::Stuck, Device::Stuck), mic),
            ((Device::Off, Device::Stuck), sound),
            // Only a confirmed inactive microphone can suppress this warning.
            ((Device::Stopping, Device::Stuck), mic),
            ((Device::On, Device::Stuck), mic),
            ((Device::Off, Device::Off), mic),
        ] {
            for hang_up in [false, true] {
                let mut calls = talking(MUTED, heard.0, heard.1);
                if hang_up {
                    assert!(calls.end(CALL).is_some());
                }
                assert!(calls.hear_end(CALL, CallEnd::DeviceStuck));
                let item = strip(&calls);
                assert_eq!(item.doing, doing, "{heard:?}");
                assert_eq!(item.stage, "ending", "no Close and no Call Again");
                assert!(item.silent && !item.again);
            }
        }
        // Other terminal states allow dismissal.
        let mut calls = talking(OPEN, Device::Off, Device::Off);
        assert!(calls.hear_end(CALL, CallEnd::Lost));
        assert_eq!(strip(&calls).stage, "over");
    }

    fn mine(state: Delivery) -> Body {
        Body::Mine("b".into(), state)
    }

    fn marks(rows: &[Row]) -> Vec<String> {
        let mut all = vec![];
        for line in lines(rows, NOW, &chrono::Utc) {
            if line.kind != "text" {
                all.push(line.label.to_string());
            }
            let marks = [&line.mark, &line.note];
            all.extend(
                marks
                    .iter()
                    .filter(|m| !m.is_empty())
                    .map(ToString::to_string),
            );
        }
        all
    }

    fn firsts(rows: &[Row]) -> Vec<(bool, String, String)> {
        let mut lines = lines(rows, NOW, &chrono::Utc);
        roll(&mut lines, "Me", "Alpha", false);
        let said = lines.iter().filter(|l| l.kind == "text");
        said.map(|l| (l.first, l.name.to_string(), l.clock.to_string()))
            .collect()
    }

    fn run(first: bool, name: &str, clock: &str) -> (bool, String, String) {
        (first, name.into(), clock.into())
    }

    #[test]
    fn a_reply_shows_whose_text_it_answers_and_where_it_is() {
        let mut list = rows(&[(0, theirs()), (1, theirs()), (2, theirs()), (3, theirs())]);
        let quote = |mine, found: Option<(u64, &str)>| {
            let found = found.map(|(id, text)| (RowId(id), text.into()));
            Some(Quote { mine, found })
        };
        list[1].quote = quote(true, Some((0, "Hi")));
        // Row 77 is stored but not loaded.
        list[2].quote = quote(false, Some((77, "Earlier")));
        list[3].quote = quote(true, None);
        let shown = lines(&list, NOW, &chrono::Utc);
        let shown = shown.iter().filter(|line| line.kind == "text");
        let shown: Vec<_> = shown
            .map(|l| {
                (
                    l.quote.as_str(),
                    l.quote_id.as_str(),
                    l.quote_mine,
                    l.quote_known,
                )
            })
            .collect();
        let missing = "This message isn't available.";
        assert_eq!(
            shown,
            [
                ("", "", false, false),
                ("Hi", "0", true, true),
                ("Earlier", "", false, true),
                (missing, "", true, false),
            ]
        );
    }

    #[test]
    fn a_text_is_read_only_after_it_was_delivered() {
        let mine = |state| Body::Mine("a".into(), state);
        let states = [Delivery::Delivered, Delivery::Unconfirmed];
        let mut list = rows(&[(0, mine(states[0])), (1, mine(states[1])), (2, theirs())]);
        list.insert(0, Row::new(RowId(0), Body::Unreadable));
        for (id, row) in (0..).zip(&mut list) {
            row.id = RowId(id);
        }
        let notes = |last: Option<u64>| {
            let mut shown = lines(&list, NOW, &chrono::Utc);
            read(&mut shown, &list, last.map(RowId));
            let read = shown.iter().filter(|line| line.note == "Read");
            read.map(|line| (line.id.to_string(), line.calm))
                .collect::<Vec<_>>()
        };
        assert_eq!(notes(Some(1)), [("1".to_owned(), true)]);
        // Nothing for an unconfirmed text, one of the friend, an unreadable or a missing one.
        for last in [None, Some(0), Some(2), Some(3), Some(9)] {
            assert!(notes(last).is_empty(), "{last:?}");
        }
    }

    #[test]
    fn unknown_smileys_of_a_newer_version_are_not_drawn() {
        let mut list = rows(&[
            (0, Body::Theirs(":) <3".into())),
            (1, Body::Theirs("a :)".into())),
        ]);
        list[0].reactions.mine = Smileys(0b101);
        list[0].reactions.theirs = Smileys(u64::MAX);
        let mut shown = lines(&list, NOW, &chrono::Utc);
        draw_smileys(&mut shown);
        let shown: Vec<_> = shown.iter().filter(|line| line.kind != "day").collect();
        assert_eq!(
            (shown[0].my_smileys, shown[0].their_smileys),
            (0b101, 0xfff)
        );
        assert_eq!(
            (shown[0].kind.as_str(), shown[1].kind.as_str()),
            ("smileys", "text")
        );
        assert_eq!(shown[0].label, ":) <3", "still what is copied");
    }

    #[test]
    fn a_long_text_is_answered_with_its_beginning_on_one_line() {
        let row = |body| Row::new(RowId(1), body);
        let long = row(Body::Theirs(format!("a\n\n  b\t{}", "é".repeat(300))));
        let (mine, text) = beginning(&long).unwrap();
        assert!(!mine && text.starts_with("a b é") && text.chars().count() == 200);
        let own = row(Body::Mine("a".into(), Delivery::Queued));
        assert_eq!(beginning(&own), Some((true, "a".into())));
        assert!(beginning(&row(Body::Unreadable)).is_none());
    }

    #[test]
    fn a_run_ends_with_the_writer_the_day_or_a_pause() {
        let day = 24 * 3600;
        let rows = rows(&[
            (-day, theirs()),
            (0, theirs()),
            (1, theirs()),
            (2, mine(Delivery::Unconfirmed)),
            (3, mine(Delivery::Delivered)),
            (900, mine(Delivery::Delivered)),
        ]);
        assert_eq!(
            firsts(&rows),
            [
                run(true, "Alpha", "8:50 PM"),
                run(true, "Alpha", "8:50 PM"),
                run(false, "Alpha", "8:50 PM"),
                run(true, "Me", "8:50 PM"),
                run(false, "Me", "8:50 PM"),
                run(true, "Me", "9:05 PM"),
            ]
        );
    }

    #[test]
    fn an_answer_starts_a_run_where_its_line_leads_to_a_picture() {
        let mut rows = rows(&[(0, theirs()), (1, theirs()), (2, theirs()), (3, theirs())]);
        // The second one answers a text that is no longer there.
        for (at, found) in [(1, Some((RowId(0), "Hi".to_owned()))), (2, None)] {
            rows[at].quote = Some(Quote { mine: false, found });
        }
        let firsts = |compact| {
            let mut lines = lines(&rows, NOW, &chrono::Utc);
            roll(&mut lines, "Me", "Alpha", compact);
            let said = lines.iter().filter(|l| l.kind == "text");
            said.map(|l| l.first).collect::<Vec<_>>()
        };
        assert_eq!(firsts(false), [true, true, true, false]);
        // Without pictures the line leads to the text.
        assert_eq!(firsts(true), [true, false, false, false]);
    }

    #[test]
    fn whatever_is_not_delivered_stays_marked() {
        let rows = rows(&[
            (0, mine(Delivery::Unconfirmed)),
            (1, mine(Delivery::Mismatched)),
            (2, mine(Delivery::Delivered)),
            (3, mine(Delivery::Delivered)),
            (4, theirs()),
        ]);
        let marks = marks(&rows);
        assert_eq!(marks.len(), 4, "{marks:?}");
        assert!(marks[1].starts_with("Not confirmed"));
        assert!(marks[2].starts_with("Not confirmed"));
        assert_eq!(marks[3], "delivered");
        let sending = self::rows(&[(0, mine(Delivery::Sending))]);
        assert_eq!(self::marks(&sending), ["Today", "sending"]);
        let queued = self::rows(&[(0, mine(Delivery::Queued)), (1, mine(Delivery::Queued))]);
        let waiting = lines(&queued, NOW, &chrono::Utc);
        let texts = waiting.iter().filter(|line| line.kind == "text");
        let shown: Vec<_> = texts.map(|t| (t.mark.as_str(), t.note.as_str())).collect();
        assert_eq!(shown, [("queued", ""), ("queued", "Queued")]);
    }

    #[test]
    fn each_day_is_named_once() {
        let day = 24 * 3600;
        let rows = rows(&[
            (-day, theirs()),
            (0, theirs()),
            (60, theirs()),
            (900, theirs()),
        ]);
        assert_eq!(marks(&rows), ["Yesterday", "Today"]);
    }

    #[test]
    fn a_damaged_message_keeps_its_place() {
        let mut rows = rows(&[(0, theirs()), (0, Body::Unreadable), (0, theirs())]);
        rows[1].at = None;
        let lines = lines(&rows, NOW, &chrono::Utc);
        let kinds: Vec<_> = lines.iter().map(|l| l.kind.as_str()).collect();
        assert_eq!(kinds, ["day", "text", "lost", "text"]);
    }

    #[test]
    fn impossible_times_are_left_out() {
        let mut rows = rows(&[(0, theirs()), (0, theirs())]);
        rows[0].at = Some(i64::MAX);
        rows[1].at = Some(i64::MIN);
        assert!(marks(&rows).is_empty());
        assert_eq!(firsts(&rows)[0], run(true, "Alpha", ""));
    }

    #[test]
    fn a_code_counts_down_and_ends() {
        assert_eq!(expires(NOW + 899, NOW).unwrap(), "Expires in 14:59");
        assert_eq!(expires(NOW + 5, NOW).unwrap(), "Expires in 0:05");
        assert_eq!(expires(NOW, NOW), None);
        assert_eq!(expires(i64::MIN, i64::MAX), None);
        assert!(expires(i64::MAX, i64::MIN).is_some());
    }

    #[test]
    fn a_huge_count_of_unread_messages_stays_positive() {
        let mut talks = Talks::default();
        talks.chats = vec![chat(1, "Alpha", Presence::Offline, None)];
        talks.chats[0].unread = u32::MAX;
        assert_eq!(list(&talks, "")[0].unread, i32::MAX);
    }

    fn chat(id: u64, name: &str, presence: Presence, game: Option<&str>) -> Chat {
        Chat {
            id: ChatId(id),
            name: name.into(),
            given: name.into(),
            bond: Bond::Friend,
            presence,
            playing: game.map(|game| Playing {
                game: game.into(),
                minutes: 72,
            }),
            status: String::new(),
            verified: false,
            muted: false,
            favorite: false,
            online_alert: false,
            note: String::new(),
            typing: false,
            plain: false,
            face: 0,
            unread: 0,
            route: Route::Ready,
        }
    }

    #[test]
    fn a_game_and_a_bio_show_only_during_a_connection() {
        let about = "Climbs and reads";
        let mut talks = Talks::default();
        let mut shown = |presence, game, status: &str| {
            let status = status.into();
            let friend = Chat {
                status,
                ..chat(1, "Alpha", presence, game)
            };
            let bio = bio(&friend).to_owned();
            talks.chats = vec![friend];
            let row = list(&talks, "").remove(0);
            let [state, doing, brief] = [row.state, row.doing, row.brief].map(String::from);
            (state, doing, brief, bio)
        };
        let says = |state: &str, doing: &str, brief: &str, bio: &str| {
            let [state, doing, brief, bio] = [state, doing, brief, bio].map(String::from);
            (state, doing, brief, bio)
        };
        for (game, status, during) in [
            (None, "", says("online", "", "", "")),
            // The bio belongs to the profile card, not to the list.
            (None, about, says("online", "", "", about)),
            (
                Some("Game One"),
                about,
                says("play", "Game One, 1 h 12 min", "Game One", about),
            ),
        ] {
            assert_eq!(shown(Presence::Online, game, status), during);
            for presence in [Presence::Offline, Presence::Reconnecting] {
                assert_eq!(shown(presence, game, status), says("offline", "", "", ""));
            }
        }
    }

    #[test]
    fn a_background_retry_looks_like_any_other_absence() {
        let mut talks = Talks::default();
        talks.chats = vec![
            chat(1, "Alpha", Presence::Reconnecting, None),
            chat(2, "Bravo", Presence::Online, None),
            chat(3, "Charlie", Presence::Offline, None),
        ];
        talks.look.now.order = Order::Connected;
        let sorted = list(&talks, "");
        let names: Vec<_> = sorted.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["Bravo", "Alpha", "Charlie"]);
        for chat in talks.chats.clone() {
            let talk = talks.talk(chat.id);
            let shown = notice(false, Connection::Online, &chat, talk);
            assert_eq!(shown, Notice::default());
            assert_eq!(standing(&chat), "");
        }
    }

    #[test]
    fn a_request_is_never_among_the_chats() {
        let mut talks = Talks::default();
        talks.chats = vec![
            chat(1, "Delta", Presence::Offline, None),
            chat(2, "Bravo", Presence::Offline, None),
            chat(3, "alpha", Presence::Online, Some("Game One")),
            chat(4, "Charlie", Presence::Online, None),
        ];
        talks.requests = vec![Request {
            id: RequestId(1),
            known: RequestMatch::New,
            name: "Echo".into(),
            at: NOW,
        }];
        let names = |talks: &mut Talks, find: &str, order: Order| -> Vec<String> {
            talks.look.now.order = order;
            let found = list(talks, find);
            found.iter().map(|f| f.name.to_string()).collect()
        };
        let all = ["Delta", "Bravo", "alpha", "Charlie"];
        assert_eq!(names(&mut talks, "", Order::Newest), all);
        assert_eq!(names(&mut talks, " DEL", Order::Newest), ["Delta"]);
        assert_eq!(names(&mut talks, "ch", Order::Newest), ["Charlie"]);
        let connected = ["alpha", "Charlie", "Delta", "Bravo"];
        assert_eq!(names(&mut talks, "", Order::Connected), connected);
        let named = ["alpha", "Bravo", "Charlie", "Delta"];
        assert_eq!(names(&mut talks, "", Order::Name), named);
        // Favorites come first, and among themselves follow the same order.
        for i in [1, 3] {
            talks.chats[i].favorite = true;
        }
        for (order, wanted) in [
            (Order::Newest, ["Bravo", "Charlie", "Delta", "alpha"]),
            (Order::Connected, ["Charlie", "Bravo", "alpha", "Delta"]),
            (Order::Name, ["Bravo", "Charlie", "alpha", "Delta"]),
        ] {
            assert_eq!(names(&mut talks, "", order), wanted);
        }
        assert_eq!(
            names(&mut talks, "l", Order::Name),
            ["Charlie", "alpha", "Delta"]
        );
        assert_eq!(list(&talks, "alpha")[0].doing, "Game One, 1 h 12 min");
        assert_eq!(list(&talks, "delta")[0].doing, "");
        assert!(names(&mut talks, "echo", Order::Newest).is_empty());

        // The filter and the sort order apply only to chats.
        let asking = requests(&talks);
        assert_eq!(asking.len(), 1);
        assert_eq!((&*asking[0].id, &*asking[0].name), ("r1", "Echo"));
        assert_eq!(asking[0].doing, "Wants to be friends");
        talks.requests[0].known = RequestMatch::SameKey(ChatId(3));
        assert_eq!(requests(&talks)[0].doing, "Already connected");
        talks.chats[2].presence = Presence::Offline;
        assert_eq!(requests(&talks)[0].doing, "Wants to pair again");
    }

    #[test]
    fn a_request_stays_behind_the_bell_until_its_answer_is_final() {
        let ask = |id| Request {
            id: RequestId(id),
            known: RequestMatch::New,
            name: "Alpha".into(),
            at: 0,
        };
        let waiting = |talks: &Talks| -> Vec<_> {
            let rows = requests(talks).into_iter();
            rows.map(|r| (r.id.to_string(), r.doing.to_string()))
                .collect()
        };
        let row = |id: &str, says: &str| (id.to_owned(), says.to_owned());
        let asks = "Wants to be friends";
        for (accept, how) in [(true, Answered::Gone), (false, Answered::Declined)] {
            let mut talks = Talks::default();
            talks.hear(Tell::Requests(vec![ask(1), ask(2)]));
            assert_eq!(waiting(&talks), [row("r2", asks), row("r1", asks)]);
            assert!(talks.answer(RequestId(2), accept).is_some());
            let sending = [row("r2", "Sending your answer"), row("r1", asks)];
            assert_eq!(waiting(&talks), sending);
            // The worker takes it from its list before the outcome is known.
            talks.hear(Tell::Requests(vec![ask(1)]));
            assert_eq!(waiting(&talks), sending);
            let request = RequestId(2);
            talks.hear(Tell::Answered { request, how });
            assert_eq!(waiting(&talks), [row("r1", asks)]);
        }
    }

    #[test]
    fn only_a_matching_key_can_request_pairing_again() {
        let known = RequestMatch::SameKey(ChatId(0));
        assert_eq!(request_status(known, true), "Already connected");
        assert_eq!(request_status(known, false), "Wants to pair again");
        assert_eq!(
            request_status(RequestMatch::SameName, false),
            "Wants to be friends"
        );
    }

    #[test]
    fn a_known_name_with_another_key_is_pointed_out() {
        let say = |known| advice(known, "Alpha", false, false);
        assert!(say(RequestMatch::SameName).contains("called Alpha"));
        let known = RequestMatch::SameKey(ChatId(0));
        assert!(say(known).contains("friends with Alpha"));
        assert!(say(known).contains("queued messages"));
        assert!(advice(known, "Alpha", false, true).contains("leave it pending"));
        assert!(!say(RequestMatch::New).contains("Alpha"));
        // Use the authenticated key to distinguish requests with identical display names.
        let rival = |known| advice(known, "Alpha", true, false);
        assert_eq!(rival(RequestMatch::New), rival(RequestMatch::SameName));
        assert_ne!(rival(RequestMatch::New), say(RequestMatch::New));
        for proven in [RequestMatch::SameKey(ChatId(0)), RequestMatch::Returning] {
            assert_eq!(rival(proven), say(proven));
        }
        assert!(say(RequestMatch::Returning).contains("Alpha, who you removed"));
    }

    #[test]
    fn requests_with_the_same_name_at_the_same_time_are_noticed() {
        let ask = |id, name: &str| Request {
            id: RequestId(id),
            known: RequestMatch::New,
            name: name.into(),
            at: 0,
        };
        let mut talks = Talks::default();
        talks.requests = vec![ask(1, "Alpha"), ask(2, "Bravo")];
        assert!(!talks.requests.iter().any(|r| talks.has_rival(r)));
        talks.requests.push(ask(3, "ALPHA"));
        let rivals = talks.requests.iter().map(|r| talks.has_rival(r));
        assert_eq!(rivals.collect::<Vec<_>>(), [true, false, true]);
    }

    #[test]
    fn friends_with_the_same_name_are_noticed_on_both_sides() {
        let mut talks = Talks::default();
        let (first, second) = (
            chat(1, "\u{c4}lpha", Presence::Offline, None),
            chat(2, "\u{e4}LPHA", Presence::Offline, None),
        );
        talks.chats = vec![first.clone(), chat(3, "Alpha", Presence::Offline, None)];
        assert!(
            !talks.has_namesake(&first),
            "not itself, and not a similar name"
        );
        talks.chats.push(second.clone());
        assert!(talks.has_namesake(&first) && talks.has_namesake(&second));
        assert!(namesake(&second.name).detail.contains(&second.name));
        talks.chats[2].bond = Bond::Removed;
        assert!(!talks.has_namesake(&first), "they aren't a friend anymore");
    }

    #[test]
    fn a_lost_route_asks_for_another_pairing_and_an_unreadable_one_does_not() {
        let mut talks = Talks::default();
        let mut friend = chat(1, "Bravo", Presence::Offline, None);
        let shown = |talks: &mut Talks, friend: &Chat, connection| {
            talks.hear(Tell::Chats(vec![friend.clone()]));
            let talk = talks.talk(friend.id);
            (
                notice(false, connection, friend, talk),
                ready(false, connection, friend, talk),
            )
        };
        let (before, writable) = shown(&mut talks, &friend, Connection::Online);
        assert!(before == Notice::default() && writable);
        for (route, cause) in [
            (Route::Missing, "There is no saved connection."),
            (Route::Damaged, "The saved connection is damaged."),
        ] {
            friend.route = route;
            // Neither going online nor another attempt can help.
            for connection in [Connection::Online, Connection::Offline] {
                for presence in [Presence::Offline, Presence::Reconnecting] {
                    friend.presence = presence;
                    let (notice, writable) = shown(&mut talks, &friend, connection);
                    assert_eq!(notice.headline, cause);
                    assert_eq!(notice.detail, "Pair again. Queued messages won't be sent.");
                    assert!(notice.action == ADD_FRIEND && !writable && read_only(&friend));
                }
            }
        }
        friend.presence = Presence::Offline;
        friend.route = Route::ClockBehind;
        let (notice, writable) = shown(&mut talks, &friend, Connection::Online);
        assert_eq!(notice.headline, "Check your date and time");
        assert!(notice.action.is_empty() && writable && !read_only(&friend));
        let (notice, _) = shown(&mut talks, &friend, Connection::Offline);
        assert_eq!(notice.action, GO_ONLINE);
        friend.route = Route::Unavailable;
        let (notice, writable) = shown(&mut talks, &friend, Connection::Online);
        assert_eq!(notice.headline, "Can't read or save the connection");
        assert_eq!(notice.detail, "Damson will retry automatically.");
        assert!(notice.action.is_empty() && writable && !read_only(&friend));
        let (notice, _) = shown(&mut talks, &friend, Connection::Offline);
        assert_eq!(notice.action, GO_ONLINE);
    }

    #[test]
    fn whoever_is_not_a_friend_can_only_be_read() {
        let mut talks = Talks::default();
        // Ignore stale connection state after the friendship ends.
        let friend = chat(1, "Bravo", Presence::Online, Some("Game One"));
        let ended = |id, name: &str, bond| Chat {
            id: ChatId(id),
            name: name.into(),
            bond,
            ..friend.clone()
        };
        let removed = ended(2, "Charlie", Bond::Removed);
        let blocked_ones = [
            ended(3, "Delta", Bond::Blocked),
            ended(4, "alpha", Bond::Blocked),
        ];
        talks.chats = vec![friend.clone(), removed.clone()];
        talks.chats.extend(blocked_ones.clone());
        let shown = list(&talks, "");
        let says =
            |i: usize| [&shown[i].state, &shown[i].doing, &shown[i].brief].map(|s| s.as_str());
        assert_eq!(says(1), ["offline", "removed", "removed"]);
        assert_eq!(says(2), ["offline", "blocked", "blocked"]);
        let names = blocked(&talks).into_iter().map(|c| c.name.to_string());
        assert_eq!(names.collect::<Vec<_>>(), ["alpha", "Delta"]);
        for (chat, action) in [(&removed, ADD_FRIEND), (&blocked_ones[0], UNBLOCK)] {
            for connection in [Connection::Online, Connection::Offline] {
                let talk = talks.talk(chat.id);
                assert_eq!(notice(false, connection, chat, talk).action, action);
                assert!(!ready(false, connection, chat, talk));
            }
            // A delayed response must not hide the warning.
            let why = Some(Problem::DiskFull);
            talks.hear(Tell::NotReceived { chat: chat.id, why });
            let said = notice(false, Connection::Online, chat, talks.talk(chat.id));
            assert_eq!(said.action, action);
            let why = Problem::NewerHistory;
            talks.hear(Tell::NoHistory { chat: chat.id, why });
            let said = notice(false, Connection::Online, chat, talks.talk(chat.id));
            assert_eq!(said.headline, "Messages can't be shown");
        }
    }

    #[test]
    fn a_friendship_never_ends_without_a_question() {
        let friend = chat(1, "Alpha", Presence::Online, None);
        for change in [Management::Remove, Management::Block] {
            let (headline, _, action) = parting(&change, &friend).unwrap();
            assert_eq!(headline, format!("{action} Alpha?"));
            let why = ManageProblem::Storage(Problem::DiskFull);
            let (_, said) = unmanaged(&change, why, &friend);
            assert!(said.contains("disk is full") && said.contains("still reach you"));
        }
        assert!(parting(&Management::Unblock, &friend).is_none());
        // A valid invitation could reveal online presence to a blocked contact.
        for bond in [Bond::Friend, Bond::Removed] {
            let mut chat = friend.clone();
            chat.bond = bond;
            let (_, text, _) = parting(&Management::Block, &chat).unwrap();
            assert!(text.contains("this profile") && !text.contains("online"));
        }
        // The contact change took effect, but persistence is uncertain.
        for change in [
            Management::Rename("Bravo".into()),
            Management::Remove,
            Management::Block,
            Management::Unblock,
        ] {
            let (headline, said) = unmanaged(&change, ManageProblem::DurabilityUnknown, &friend);
            assert_eq!(headline, "This change may not be saved");
            assert!(said.contains("works now") && said.contains("restart"));
        }
    }

    #[test]
    fn each_relay_failure_has_its_own_advice() {
        let said = |last, checking| relays(Relays { last, checking });
        let failures = [
            RelayStatus::Empty,
            RelayStatus::Unavailable,
            RelayStatus::Unreachable,
        ];
        let texts = failures.map(|failure| {
            let text = said(Some(failure), false);
            assert_eq!(said(Some(failure), true), text, "stays during a new check");
            assert!(text.contains("again later"), "{failure:?}");
            text
        });
        assert!(texts[0] != texts[1] && texts[1] != texts[2] && texts[0] != texts[2]);
        for checking in [false, true] {
            assert_eq!(said(None, checking), "");
            assert_eq!(said(Some(RelayStatus::Ready), checking), "");
        }
    }

    #[test]
    fn a_request_says_that_it_was_sent_only_after_it_arrived() {
        let ticket = crate::link::Ticket(1);
        assert!(joining(Joining::Asked(ticket)).starts_with("Request sent"));
        let failed = [
            CodeProblem::NotValid,
            CodeProblem::NotFound,
            CodeProblem::NotConnected,
            CodeProblem::AlreadyConnected,
            CodeProblem::Stopped,
            CodeProblem::Declined,
            CodeProblem::Blocked,
            CodeProblem::ContactLimit,
            CodeProblem::Pending,
            CodeProblem::Uncertain,
        ]
        .map(Joining::Failed);
        let running = [Joining::Looking(ticket), Joining::Stopping(ticket)];
        for state in failed.into_iter().chain(running) {
            let said = joining(state);
            assert!(!said.is_empty() && !said.contains("sent"), "{state:?}");
        }
        assert_eq!(joining(Joining::Idle), "");
    }

    #[test]
    fn pending_rows_show_how_the_last_attempt_ended() {
        let person = |id, name: &str, state| Unfinished {
            id,
            name: name.into(),
            state,
        };
        let mut talks = Talks::default();
        talks.hear(Tell::Connection(Connection::Online));
        let people = vec![
            person(1, "Alpha", Resume::Ready(10)),
            person(2, "Bravo", Resume::Trying),
            person(3, "Charlie", Resume::Failed(11)),
            person(4, "Delta", Resume::Unavailable(12)),
            person(5, "Echo", Resume::Lost),
            person(6, "Foxtrot", Resume::ClockBehind(13)),
        ];
        talks.hear(Tell::Unfinished(None, people));
        let shown = |talks: &Talks| -> Vec<(String, bool)> {
            let people = unfinished(talks).into_iter();
            people.map(|p| (p.note.into(), p.trying)).collect()
        };
        let before = shown(&talks);
        assert_eq!(before[0], (String::new(), false));
        assert_eq!(before[1], (String::new(), true));
        assert_eq!(before[2], ("Couldn't connect.".into(), false));
        assert_eq!(before[3], ("Storage error.".into(), false));
        assert_eq!(before[4], ("Use a new code.".into(), false));
        assert_eq!(before[5], ("Check date and time.".into(), false));
        let lost = unfinished(&talks).into_iter().map(|p| p.lost);
        assert_eq!(
            lost.collect::<Vec<_>>(),
            [false, false, false, false, true, false]
        );
        assert!(talks.resume(5).is_none());
        // Advise another attempt only while a row still offers one.
        let shown_now = unfinished(&talks);
        assert_eq!(unfinished_advice(&[]), "");
        assert!(unfinished_advice(&shown_now).contains("Try again"));
        assert!(unfinished_advice(&shown_now[3..5]).contains("Try again"));
        assert!(!unfinished_advice(&shown_now[4..5]).contains("ry again"));
        // A new attempt hides the previous result.
        for id in [3, 4] {
            assert!(talks.resume(id).is_some());
        }
        assert_eq!(
            shown(&talks)[2..4],
            [(String::new(), true), (String::new(), true)]
        );
        talks.hear(Tell::Connection(Connection::Offline));
        assert!(shown(&talks).iter().all(|p| !p.1));
        // Pending contacts belong to Add Friend, not to the chat list.
        assert!(list(&talks, "").is_empty());
    }

    #[test]
    fn a_shared_name_is_pointed_out_without_identifying_anyone() {
        let person = |id, name: &str| Unfinished {
            id,
            name: name.into(),
            state: Resume::Failed(id),
        };
        let mut talks = Talks::default();
        talks.hear(Tell::Chats(vec![chat(1, "Alpha", Presence::Online, None)]));
        let people = [
            person(4, "ALPHA"),
            person(5, "Bravo"),
            person(6, "bravo"),
            person(7, "Charlie"),
        ];
        talks.hear(Tell::Unfinished(None, people.into()));
        let failed = "Couldn't connect.";
        let before = unfinished(&talks);
        assert!(before.iter().all(|p| p.note == failed));
        assert_eq!(before[0].name_warning, "This name is also in your list.");
        assert_eq!(before[1].name_warning, "This name is here more than once.");
        assert_eq!(before[2].name_warning, before[1].name_warning);
        assert!(before[3].name_warning.is_empty());
        talks.hear(Tell::Connection(Connection::Online));
        assert!(talks.resume(5).is_some());
        let after = unfinished(&talks);
        assert!(after[1].trying && after[1].note.is_empty());
        for (old, new) in before.iter().zip(&after) {
            assert_eq!(old.name_warning, new.name_warning);
        }
    }

    #[test]
    fn a_notice_names_what_needs_an_answer_first() {
        let friend = |presence| chat(1, "Alpha", presence, None);
        let (there, lost) = (friend(Presence::Online), friend(Presence::Reconnecting));
        let id = there.id;
        let mut talks = Talks::default();
        let (on, off) = (Connection::Online, Connection::Offline);
        let quiet = Notice::default();
        assert_eq!(notice(false, on, &there, talks.talk(id)), quiet);
        assert_eq!(notice(false, off, &there, talks.talk(id)).action, GO_ONLINE);
        assert_eq!(notice(false, on, &lost, talks.talk(id)), quiet);
        assert_eq!(notice(false, off, &lost, talks.talk(id)).action, GO_ONLINE);
        let why = Problem::KeysUnavailable;
        talks.hear(Tell::NoHistory { chat: id, why });
        let headline = |talks: &mut Talks, c, chat| notice(false, c, chat, talks.talk(id)).headline;
        for chat in [&there, &lost] {
            assert_eq!(headline(&mut talks, on, chat), "Messages can't be shown");
            assert_eq!(headline(&mut talks, off, chat), "You are offline");
        }
        let why = Some(Problem::DiskFull);
        talks.hear(Tell::NotReceived { chat: id, why });
        let received = "A message can't be received";
        assert_eq!(headline(&mut talks, off, &lost), received);
        talks.talk(id).write("a".into());
        let Some(Ask::Send { chat, ticket, .. }) = talks.submit(id) else {
            panic!("not sent");
        };
        talks.hear(Tell::Checking { chat, ticket });
        assert_eq!(headline(&mut talks, on, &there), "Checking");
        assert!(
            notice(false, on, &there, talks.talk(id))
                .detail
                .contains("Incoming message")
        );
        let why = Problem::DiskFull;
        talks.hear(Tell::Refused { chat, ticket, why });
        assert_eq!(headline(&mut talks, on, &there), "Not sent");
        assert!(
            notice(false, on, &there, talks.talk(id))
                .detail
                .contains("Incoming message")
        );
        talks.hear(Tell::NotReceived { chat, why: None });
        assert!(
            !notice(false, on, &there, talks.talk(id))
                .detail
                .contains("Incoming message")
        );
        let broken = notice(true, on, &there, talks.talk(id));
        assert_eq!(broken.headline, "Damson has to be restarted");
    }

    #[test]
    fn reloading_history_cannot_hide_a_paused_outbox() {
        let mut talks = Talks::default();
        let friend = chat(1, "Alpha", Presence::Online, None);
        let id = friend.id;
        talks.hear(Tell::OutboxPaused {
            chat: id,
            why: Some(Problem::DamagedRecord),
        });
        talks.hear(Tell::Page {
            chat: id,
            rows: Vec::new(),
            older: false,
            more: false,
        });
        let talk = talks.talk(id);
        assert!(!ready(false, Connection::Online, &friend, talk));
        let banner = notice(false, Connection::Online, &friend, talk);
        assert_eq!(banner.headline, "Delivery paused");
        assert_eq!(banner.detail, "A queued text can't be read.");
        assert_eq!(banner.action, TRY_NOW);
        assert_eq!(
            notice(false, Connection::Offline, &friend, talk).action,
            GO_ONLINE
        );
        talks.hear(Tell::OutboxPaused {
            chat: id,
            why: Some(Problem::StorageBusy),
        });
        let busy = notice(false, Connection::Online, &friend, talks.talk(id));
        assert_eq!(busy.detail, "Storage is busy. Retrying.");
        talks.hear(Tell::OutboxPaused {
            chat: id,
            why: None,
        });
        assert!(ready(false, Connection::Online, &friend, talks.talk(id)));
    }

    #[test]
    fn offline_text_can_queue_but_files_still_need_both_connections() {
        let mut talks = Talks::default();
        let talk = talks.talk(ChatId(1));
        let mut friend = chat(1, "Alpha", Presence::Online, None);
        assert!(ready(false, Connection::Online, &friend, talk));
        assert!(!ready(true, Connection::Online, &friend, talk));
        assert!(ready(false, Connection::Offline, &friend, talk));
        assert!(!reachable(false, Connection::Offline, &friend, talk));
        friend.presence = Presence::Reconnecting;
        assert!(ready(false, Connection::Online, &friend, talk));
        assert!(!reachable(false, Connection::Online, &friend, talk));
        talks.hear(Tell::Chats(vec![friend.clone()]));
        let selection = talks.attach(friend.id, "file".as_ref()).unwrap();
        talks.measured(friend.id, selection, Ok(selected(12)));
        let talk = talks.talk(friend.id);
        assert!(!ready(false, Connection::Online, &friend, talk));
        friend.presence = Presence::Online;
        assert!(ready(false, Connection::Online, &friend, talk));
        assert!(!ready(false, Connection::Offline, &friend, talk));
    }

    #[test]
    fn a_caption_waits_for_a_valid_attachment_or_its_removal() {
        let friend = chat(1, "Alpha", Presence::Online, None);
        let id = friend.id;
        let mut talks = Talks::default();
        talks.hear(Tell::Chats(vec![friend.clone()]));
        let can_send = |talk: &Talk| ready(false, Connection::Online, &friend, talk);
        let path = std::path::Path::new("report.txt");
        talks.talk(id).write("With the report".into());
        for why in [
            FileProblem::TooLarge,
            FileProblem::NotAFile,
            FileProblem::Read,
        ] {
            let selection = talks.attach(id, path).unwrap();
            assert!(!can_send(talks.talk(id)));
            talks.measured(id, selection, Err(why));
            assert!(!can_send(talks.talk(id)));
            talks.detach(id);
            assert!(can_send(talks.talk(id)));
        }
        let selection = talks.attach(id, path).unwrap();
        talks.measured(id, selection, Ok(selected(12)));
        assert!(can_send(talks.talk(id)));
        let file = talks.talk(id).parcel.as_ref().unwrap();
        assert_eq!(parcel(file, true).2, "12 bytes");
        assert!(parcel(file, false).2.contains("queue text"));
        assert_eq!(talks.talk(id).draft(), "With the report");
        let Some(Ask::SendFile { ticket, .. }) = talks.submit_file(id) else {
            panic!("a checked file should be accepted");
        };
        assert!(!can_send(talks.talk(id)));
        // A changed file needs a new selection, even with the same path.
        talks.hear(Tell::FileRefused {
            chat: id,
            ticket,
            why: FileProblem::Changed,
        });
        assert!(!can_send(talks.talk(id)));
        assert!(talks.submit_file(id).is_none());
        let file = talks.talk(id).parcel.as_ref().unwrap();
        assert_eq!(parcel(file, true).2, "File changed. Attach it again.");
        let selection = talks.attach(id, path).unwrap();
        talks.measured(id, selection, Ok(selected(12)));
        assert!(can_send(talks.talk(id)));
    }

    #[test]
    fn a_code_is_shown_in_groups_of_four() {
        assert_eq!(grouped(""), "");
        assert_eq!(grouped("0a1b"), "0a1b");
        assert_eq!(grouped("0a1b2c3d4e"), "0a1b 2c3d 4e");
    }

    #[test]
    fn a_name_of_any_kind_gives_an_initial() {
        assert_eq!(initial("alpha"), "A");
        assert_eq!(initial(" \u{436}\u{443}\u{43a}"), "\u{416}");
        assert_eq!(initial(""), "");
    }

    #[test]
    fn a_found_message_is_shown_around_the_wanted_text() {
        assert_eq!(part("Good\nGAME", "game"), "Good GAME");
        // Verify offsets after a long prefix containing multibyte characters.
        let far = "\u{e9}".repeat(100) + " Go \u{c9}t\u{c9} " + &"x".repeat(400);
        let shown = part(&far, "go \u{e9}t\u{e9}");
        let start = "\u{2026}".to_owned() + &"\u{e9}".repeat(BEFORE - 1) + " Go \u{c9}t\u{c9} xxx";
        assert!(shown.starts_with(&start) && shown.ends_with("xx\u{2026}"));
        assert_eq!(shown.chars().count(), BEFORE + AFTER + 2);
        // Exercise repeated partial matches before the first full match.
        let almost = "a".repeat(60_000) + "\u{c9}";
        let shown = part(&almost, &("a".repeat(255) + "\u{e9}"));
        assert_eq!(shown.chars().count(), 1 + BEFORE + 256);
        assert!(shown.ends_with("a\u{c9}"));
        // Without a match, the excerpt starts at the beginning of the message.
        assert_eq!(part("Something else", "missing"), "Something else");
        assert_eq!(part("", "missing"), "");
    }

    #[test]
    fn found_messages_say_who_wrote_them_and_when() {
        let mut talks = Talks::default();
        let Some(Ask::Search { chat, ticket, .. }) = talks.search(ChatId(1), "go") else {
            panic!("core isn't asked");
        };
        assert_eq!(search_note(&talks.search), "Searching");
        let mut rows = rows(&[
            (0, Body::Mine("Go on".into(), Delivery::Delivered)),
            (-86_400, Body::Theirs("Let's go".into())),
            (0, Body::Unreadable),
        ]);
        rows[1].at = None;
        talks.hear(Tell::Found {
            chat,
            ticket,
            rows,
            more: false,
            incomplete: false,
        });
        let found = hits(&talks.search, ("Me", 0), ("Alpha", 0), NOW, &chrono::Utc);
        assert_eq!(found.len(), 2, "a damaged message has no text to show");
        assert_eq!(
            (found[0].name.as_str(), found[1].name.as_str()),
            ("Me", "Alpha")
        );
        assert!(found[0].time.starts_with("Today, ") && found[1].time.is_empty());
        assert_eq!(
            (found[1].part.as_str(), found[1].initial.as_str()),
            ("Let's go", "A")
        );
        assert_eq!(search_note(&talks.search), "");
        talks.search.more = true;
        assert!(search_note(&talks.search).starts_with("The newest 3 "));
        talks.search.rows.clear();
        assert_eq!(search_note(&talks.search), "Nothing found");
    }

    #[test]
    fn a_search_never_hides_that_messages_were_missing() {
        let mut search = Search::default();
        (search.state, search.incomplete) = (Finding::Done, true);
        let note = search_note(&search);
        assert_eq!(note, format!("Nothing found. {UNREAD}"));
        search.rows = rows(&[(0, Body::Theirs("Go".into()))]);
        assert_eq!(search_note(&search), UNREAD);
        search.more = true;
        assert!(search_note(&search).starts_with("The newest 1 "));
        assert!(search_note(&search).ends_with(UNREAD));
    }

    #[test]
    fn a_search_that_fails_never_speaks_of_saving() {
        let mut search = Search::default();
        search.state = Finding::Failed(Problem::StorageBusy);
        assert_eq!(
            search_note(&search),
            "History is busy. Please try your search again."
        );
        search.state = Finding::Failed(Problem::IncompleteHistory);
        assert_eq!(search_note(&search), why(Problem::IncompleteHistory));
        assert!(why(Problem::StorageBusy).starts_with("Saving takes longer"));
    }

    #[test]
    fn draft_warnings_explain_recovery_even_while_offline() {
        let mut talks = Talks::default();
        let friend = chat(1, "Alpha", Presence::Offline, None);
        talks.hear(Tell::DraftUnavailable {
            chat: friend.id,
            why: Problem::DamagedRecord,
        });
        let said = notice(false, Connection::Offline, &friend, talks.talk(friend.id));
        assert_eq!(said.detail, "The saved draft is damaged.");
        talks.talk(friend.id).write("next".into());
        let Some(Ask::KeepDraft { chat, ticket, .. }) = talks.keep_drafts(false).pop() else {
            panic!("missing draft save");
        };
        talks.hear(Tell::DraftKept {
            chat,
            ticket,
            result: Err(Problem::StorageBusy),
        });
        let said = notice(false, Connection::Offline, &friend, talks.talk(friend.id));
        assert!(said.detail.contains("when you type"));
    }

    #[test]
    fn a_draft_that_is_not_saved_is_said_even_while_offline() {
        let mut talks = Talks::default();
        let friend = chat(1, "Alpha", Presence::Offline, None);
        talks.talk(friend.id).write("go".into());
        let Some(Ask::KeepDraft { chat, ticket, .. }) = talks.keep_drafts(false).pop() else {
            panic!("core isn't asked");
        };
        let result = Err(Problem::DiskFull);
        talks.hear(Tell::DraftKept {
            chat,
            ticket,
            result,
        });
        let said = notice(false, Connection::Offline, &friend, talks.talk(chat));
        assert_eq!(said.headline, "Your text isn't saved");
        assert!(said.detail.starts_with("The disk is full."));
    }

    #[test]
    fn sizes_use_the_unit_of_the_whole_file() {
        for (size, whole, text) in [
            (0, 0, "0 bytes"),
            (1, 1, "1 byte"),
            (999, 999, "999 bytes"),
            (1_000, 1_000, "1.0 KB"),
            (9_949, 9_949, "9.9 KB"),
            (9_950, 9_950, "10 KB"),
            (999_499, 999_499, "999 KB"),
            (999_500, 999_500, "1.0 MB"),
            (100_000_000, 100_000_000, "100 MB"),
            (0, 2_400_000, "0.0 MB"),
            (1_250_000, 2_400_000, "1.3 MB"),
            (999, 12_000, "1 KB"),
        ] {
            assert_eq!(bytes(size, whole), text);
        }
    }

    #[test]
    fn a_file_is_only_delivered_or_saved_if_that_is_certain() {
        let row = |mine, state| Row {
            id: RowId(7),
            at: None,
            quote: None,
            reactions: Default::default(),
            body: Body::File {
                mine,
                name: FileName::new("notes.txt").unwrap(),
                size: 2_000_000,
                state,
            },
        };
        let shown = |mine, state| lines(&[row(mine, state)], NOW, &chrono::Utc).remove(0);
        let full = || Some(FileProblem::Full);
        for (state, mine, theirs, note, moving) in [
            (
                FileState::Transferring(500_000),
                "0.5 of 2.0 MB",
                "0.5 of 2.0 MB",
                "",
                true,
            ),
            (FileState::Finishing, "Finishing", "Finishing", "", false),
            (FileState::Saved(None), "2.0 MB", "2.0 MB, saved", "", false),
            (
                FileState::Stopped(None),
                "2.0 MB, stopped",
                "2.0 MB, stopped",
                "",
                false,
            ),
            (
                FileState::Stopped(Some(FileProblem::NotConnected)),
                "2.0 MB, stopped",
                "2.0 MB, stopped",
                "The connection ended.",
                false,
            ),
            (
                FileState::Unconfirmed(Some(FileProblem::NotConnected)),
                "2.0 MB",
                "2.0 MB",
                "Not confirmed. The connection ended.",
                false,
            ),
            (
                FileState::Stopped(full()),
                "2.0 MB, stopped",
                "2.0 MB, stopped",
                "The disk is full.",
                false,
            ),
            (
                FileState::Unconfirmed(full()),
                "2.0 MB",
                "2.0 MB",
                "Not confirmed. The disk is full.",
                false,
            ),
        ] {
            let certain = matches!(state, FileState::Saved(_));
            for (own, detail) in [(true, mine), (false, theirs)] {
                let line = shown(own, state.clone());
                assert_eq!((line.detail.as_str(), line.note.as_str()), (detail, note));
                assert_eq!((line.moving, line.offer), (moving, false));
                assert_eq!(line.mark == "delivered", own && certain, "{detail}");
                assert_eq!((line.id.as_str(), line.mine), ("7", own));
            }
        }
        let retained = shown(
            false,
            FileState::Retained {
                width: 640,
                height: 480,
            },
        );
        assert_eq!(retained.detail, "2.0 MB, stored in chat");
        assert!(!retained.moving && !retained.offer && retained.mark != "delivered");
        let line = shown(false, FileState::Saved(Some("notes (2).txt".into())));
        assert_eq!(line.detail, "2.0 MB, saved as notes (2).txt");
        let [mine, theirs] = [true, false].map(|own| shown(own, FileState::Unconfirmed(None)).note);
        assert!(mine.contains("may have arrived") && theirs.contains("may be in your folder"));
        assert!(shown(true, FileState::Waiting).moving);
        // Restrict the delivery check to the newest outgoing row.
        let text = Row {
            id: RowId(8),
            at: None,
            quote: None,
            reactions: Default::default(),
            body: Body::Mine("Here".into(), Delivery::Delivered),
        };
        let both = lines(
            &[row(true, FileState::Saved(None)), text],
            NOW,
            &chrono::Utc,
        );
        assert_eq!(
            (both[0].mark.as_str(), both[1].mark.as_str()),
            ("", "delivered")
        );
    }

    #[test]
    fn progress_never_leaves_the_bar() {
        let name = FileName::new("a").unwrap();
        for (written, size, part) in [(0, 0, 1.0), (5, 0, 1.0), (1, 4, 0.25), (9, 4, 1.0)] {
            assert_eq!(
                file(true, &name, size, &FileState::Transferring(written)).part,
                part
            );
        }
    }
}
