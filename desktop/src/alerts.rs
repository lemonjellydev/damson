//! Decides which news alerts the user outside the conversation, and how.
//! Compares the current state with the last one, so every message, offer, request
//! and call alerts at most once. Nothing here changes unread counts or requests.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::link::{Alerts, Bond, CallId, ChatId, Connection, Presence, RequestId};
use crate::talks::Talks;

/// Messages that arrive together make one sound.
const PAUSE: Duration = Duration::from_secs(2);
/// A friend who was away for less than this comes back without an alert. Covers
/// interruptions and the friends who are already there when this user goes online.
const AWAY: Duration = Duration::from_secs(60);
/// Characters of a message in a banner.
const EXCERPT: usize = 120;

/// What a banner is about. A later banner with the same key replaces it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Key {
    Chat(ChatId),
    /// A file that waits for permission in this conversation.
    File(ChatId),
    /// This friend connected.
    Online(ChatId),
    Request(RequestId),
    Call(CallId),
}

impl Key {
    /// Identifies the banner to the system. Contains no names or profile identifiers.
    pub fn id(self) -> String {
        match self {
            Self::Chat(id) => format!("chat-{}", id.0),
            Self::File(id) => format!("file-{}", id.0),
            Self::Online(id) => format!("online-{}", id.0),
            Self::Request(id) => format!("request-{}", id.0),
            Self::Call(CallId::Mine(ticket)) => format!("call-mine-{}", ticket.0),
            Self::Call(CallId::Theirs(n)) => format!("call-{n}"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Banner {
    pub key: Key,
    /// Whose picture belongs to it. Nobody's for a request from a stranger.
    pub friend: Option<ChatId>,
    pub title: String,
    pub text: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Steps {
    pub show: Vec<Banner>,
    /// Banners whose subject was seen, answered or withdrawn.
    pub clear: Vec<Key>,
    pub sound: bool,
    /// Ask for attention in the dock or taskbar.
    pub nudge: bool,
}

/// What the user can see at the moment.
#[derive(Clone, Copy, Debug, Default)]
pub struct Scene {
    /// A window of Damson has the keyboard focus.
    pub active: bool,
    /// The focused conversation shows its newest messages.
    pub watched: Option<ChatId>,
}

/// News about one subject. A higher number is news, a lower one is not.
struct News {
    count: u32,
    friend: Option<ChatId>,
    title: String,
    text: String,
    muted: bool,
}

#[derive(Default)]
pub struct Watch {
    /// Everything pending when the state was last compared.
    known: HashMap<Key, u32>,
    shown: Vec<Key>,
    sounded: Option<Instant>,
    /// Since when each chat has had no connection while this user was online.
    away: HashMap<ChatId, Instant>,
    /// Friends to announce, until they leave or their conversation is seen.
    arrived: HashSet<ChatId>,
    /// Banners could include the text of a message.
    previews: bool,
}

impl Watch {
    fn greet(&mut self, talks: &Talks, scene: Scene, now: Instant) {
        if talks.me.connection == Connection::Offline {
            self.away.clear();
            self.arrived.clear();
            return;
        }
        for chat in &talks.chats {
            let id = chat.id;
            if chat.bond != Bond::Friend || chat.presence != Presence::Online {
                self.away.entry(id).or_insert(now);
                self.arrived.remove(&id);
                continue;
            }
            let since = self.away.remove(&id);
            if since.is_some_and(|at| now.saturating_duration_since(at) >= AWAY) {
                self.arrived.insert(id);
            }
            if !chat.online_alert || scene.watched == Some(id) {
                self.arrived.remove(&id);
            }
        }
    }

    pub fn update(&mut self, talks: &Talks, scene: Scene, now: Instant) -> Steps {
        let settings = talks.alerts.now;
        self.greet(talks, scene, now);
        let pending = pending(talks, settings, &self.arrived);
        let mut steps = Steps::default();
        for (key, news) in &pending {
            let rose = news.count > self.known.get(key).copied().unwrap_or(0);
            let watched =
                matches!(key, Key::Chat(id) | Key::File(id) if scene.watched == Some(*id));
            if !rose || watched || news.muted || settings.quiet {
                continue;
            }
            steps.sound |= settings.sounds;
            // The unread mark, the bell or the call itself is already in view.
            if scene.active {
                continue;
            }
            // Nobody waits for an answer when a friend connects.
            steps.nudge |= !matches!(key, Key::Online(_));
            if settings.banners {
                steps.show.push(Banner {
                    key: *key,
                    friend: news.friend,
                    title: news.title.clone(),
                    text: news.text.clone(),
                });
            }
        }
        let hidden = std::mem::replace(&mut self.previews, settings.previews) && !settings.previews;
        let over = |key: &Key| match pending.iter().find(|(k, _)| k == key) {
            // Choosing silence also takes away what is still on the screen.
            Some((_, news)) => {
                let words = hidden && matches!(key, Key::Chat(_));
                words || settings.quiet || news.muted || !settings.banners
            }
            None => true,
        };
        steps.clear = self.shown.iter().copied().filter(over).collect();
        self.shown.retain(|key| !steps.clear.contains(key));
        for banner in &steps.show {
            if !self.shown.contains(&banner.key) {
                self.shown.push(banner.key);
            }
        }
        self.known = pending.iter().map(|(key, n)| (*key, n.count)).collect();
        // A call rings on its own, see `rings`.
        let recent = |at: Instant| now.saturating_duration_since(at) < PAUSE;
        steps.sound &= !self.sounded.is_some_and(recent) && !rings(talks);
        if steps.sound {
            self.sounded = Some(now);
        }
        steps
    }

    /// Take away every banner, for example before the app ends.
    pub fn clear(&mut self) -> Vec<Key> {
        std::mem::take(&mut self.shown)
    }
}

fn pending(talks: &Talks, settings: Alerts, arrived: &HashSet<ChatId>) -> Vec<(Key, News)> {
    let mut all = Vec::new();
    for chat in &talks.chats {
        let mut add = |key, count, text| {
            let (title, muted) = (chat.name.clone(), chat.muted);
            all.push((
                key,
                News {
                    count,
                    friend: Some(chat.id),
                    title,
                    text,
                    muted,
                },
            ));
        };
        if chat.unread > 0 {
            let words = settings.previews.then(|| talks.newest_text(chat.id));
            let text = match (chat.unread, words.flatten()) {
                (_, Some(words)) => excerpt(words),
                (1, None) => "New message".to_owned(),
                (n, None) => format!("{n} new messages"),
            };
            add(Key::Chat(chat.id), chat.unread, text);
        }
        if talks.has_new_offer(chat.id) {
            add(Key::File(chat.id), 1, "Wants to send you a file".to_owned());
        }
        if arrived.contains(&chat.id) {
            add(Key::Online(chat.id), 1, "Is connected now".to_owned());
        }
    }
    for request in &talks.requests {
        all.push((
            Key::Request(request.id),
            News {
                count: 1,
                friend: None,
                title: request.name.clone(),
                text: "Friend request".to_owned(),
                muted: false,
            },
        ));
    }
    if let Some(call) = talks.calls.live().filter(|c| c.incoming())
        && let Some(chat) = talks.chat(call.chat)
    {
        all.push((
            Key::Call(call.id),
            News {
                count: 1,
                friend: Some(chat.id),
                title: chat.name.clone(),
                text: "Incoming call".to_owned(),
                muted: chat.muted,
            },
        ));
    }
    all
}

/// News in all conversations that may alert, for the dock and the taskbar.
/// Do Not Disturb keeps it.
pub fn unread(talks: &Talks) -> u32 {
    let chats = talks.chats.iter().filter(|c| !c.muted);
    let news = chats.map(|c| {
        c.unread
            .saturating_add(u32::from(talks.has_new_offer(c.id)))
    });
    news.fold(0, u32::saturating_add)
}

/// The subject of a banner that the user picked, unless it is over.
pub fn subject(talks: &Talks, id: &str) -> Option<Key> {
    let chats = talks.chats.iter();
    let chats = chats.flat_map(|c| [Key::Chat(c.id), Key::File(c.id), Key::Online(c.id)]);
    let requests = talks.pending_requests().into_iter();
    let requests = requests.map(|r| Key::Request(r.id));
    chats.chain(requests).find(|key| key.id() == id)
}

/// An incoming call that may not interrupt. It stays answerable in the list.
pub fn silenced(talks: &Talks) -> bool {
    let caller = talks.calls.live().filter(|c| c.incoming());
    let caller = caller.and_then(|c| talks.chat(c.chat));
    caller.is_some_and(|chat| talks.alerts.now.quiet || chat.muted)
}

/// Whether an unanswered call makes a sound now.
pub fn rings(talks: &Talks) -> bool {
    let incoming = talks.calls.live().is_some_and(|c| c.incoming());
    incoming && talks.alerts.now.sounds && !silenced(talks)
}

/// One line of a message, without characters that could disguise the banner.
fn excerpt(text: &str) -> String {
    let plain = |c: char| if c.is_whitespace() { ' ' } else { c };
    let hidden =
        |c: &char| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let line: String = text.chars().map(plain).filter(|c| !hidden(c)).collect();
    let words: Vec<_> = line.split(' ').filter(|w| !w.is_empty()).collect();
    let line = words.join(" ");
    match line.char_indices().nth(EXCERPT) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::{
        Body, CallPhase, CallState, Chat, FileName, FileState, OfferId, Row, RowId, Tell,
    };

    const NORTH: ChatId = ChatId(1);
    const SOUTH: ChatId = ChatId(2);

    fn chat(id: ChatId, name: &str) -> Chat {
        Chat {
            id,
            name: name.into(),
            given: name.into(),
            bond: Bond::Friend,
            presence: Presence::Online,
            playing: None,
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
            route: Default::default(),
        }
    }

    /// The window state, the rules and a clock that moves past the pause between sounds.
    struct Desk {
        talks: Talks,
        chats: Vec<Chat>,
        watch: Watch,
        scene: Scene,
        now: Instant,
    }

    impl Desk {
        fn new() -> Self {
            let chats = vec![chat(NORTH, "North"), chat(SOUTH, "South")];
            let mut talks = Talks::default();
            talks.hear(Tell::Chats(chats.clone()));
            Self {
                talks,
                chats,
                watch: Watch::default(),
                scene: Scene::default(),
                now: Instant::now(),
            }
        }

        fn step(&mut self) -> Steps {
            self.now += PAUSE;
            self.watch.update(&self.talks, self.scene, self.now)
        }

        fn unread(&mut self, id: ChatId, unread: u32) -> Steps {
            let chat = self.chats.iter_mut().find(|c| c.id == id).unwrap();
            chat.unread = unread;
            self.talks.hear(Tell::Chats(self.chats.clone()));
            self.step()
        }

        fn mute(&mut self, id: ChatId, on: bool) -> Steps {
            self.chats.iter_mut().find(|c| c.id == id).unwrap().muted = on;
            self.talks.hear(Tell::Chats(self.chats.clone()));
            self.step()
        }

        fn all(&mut self, presence: Presence) -> Steps {
            for chat in &mut self.chats {
                chat.presence = presence;
            }
            self.talks.hear(Tell::Chats(self.chats.clone()));
            self.step()
        }

        fn choose(&mut self, change: impl FnOnce(&mut Alerts)) -> Steps {
            change(&mut self.talks.alerts.now);
            self.step()
        }

        fn ring(&mut self, phase: CallPhase) -> Steps {
            self.talks.hear(Tell::Call(CallState {
                id: CallId::Theirs(7),
                chat: NORTH,
                phase,
                voice: Default::default(),
            }));
            self.step()
        }

        fn says(&mut self, id: ChatId, row: u64, text: &str) {
            let body = Body::Theirs(text.into());
            let row = Row {
                id: RowId(row),
                at: None,
                quote: None,
                reactions: Default::default(),
                body,
            };
            self.talks.hear(Tell::Row { chat: id, row });
        }
    }

    fn banner(key: Key, title: &str, text: &str) -> Banner {
        Banner {
            key,
            friend: match key {
                Key::Request(_) => None,
                Key::Chat(id) | Key::File(id) | Key::Online(id) => Some(id),
                // Only North calls here.
                Key::Call(_) => Some(NORTH),
            },
            title: title.into(),
            text: text.into(),
        }
    }

    #[test]
    fn a_message_alerts_once_and_its_banner_goes_when_it_is_read() {
        let mut desk = Desk::new();
        assert_eq!(desk.step(), Steps::default());
        let steps = desk.unread(NORTH, 1);
        let key = Key::Chat(NORTH);
        assert_eq!(steps.show, [banner(key, "North", "New message")]);
        assert!(steps.sound && steps.nudge && steps.clear.is_empty());
        assert_eq!(desk.step(), Steps::default(), "the same state is no news");
        let steps = desk.unread(NORTH, 3);
        assert_eq!(steps.show, [banner(key, "North", "3 new messages")]);
        // Reading a part is no news and keeps the banner.
        assert_eq!(desk.unread(NORTH, 1), Steps::default());
        let steps = desk.unread(NORTH, 0);
        assert!(steps.clear == [key] && steps.show.is_empty() && !steps.sound);
        assert_eq!(desk.unread(NORTH, 0), Steps::default(), "cleared once");
        assert_eq!(desk.unread(NORTH, 1).show.len(), 1);
    }

    #[test]
    fn the_visible_conversation_is_silent_and_an_open_window_needs_no_banner() {
        let mut desk = Desk::new();
        desk.scene = Scene {
            active: true,
            watched: Some(NORTH),
        };
        assert_eq!(desk.unread(NORTH, 1), Steps::default());
        let steps = desk.unread(SOUTH, 1);
        assert!(steps.sound && steps.show.is_empty() && !steps.nudge);
        // Leaving the window later doesn't bring old news back.
        desk.scene = Scene::default();
        assert_eq!(desk.step(), Steps::default());
        assert_eq!(desk.unread(NORTH, 2).show.len(), 1);
    }

    #[test]
    fn silence_keeps_the_news_and_never_repeats_it_later() {
        for quiet in [true, false] {
            let mut desk = Desk::new();
            desk.unread(NORTH, 1);
            let steps = if quiet {
                desk.choose(|a| a.quiet = true)
            } else {
                desk.mute(NORTH, true)
            };
            assert_eq!(steps.clear, [Key::Chat(NORTH)], "what is shown goes too");
            assert_eq!(desk.unread(NORTH, 2), Steps::default());
            // The number in the dock and taskbar leaves out muted friends only.
            assert_eq!(unread(&desk.talks), if quiet { 2 } else { 0 });
            let other = desk.unread(SOUTH, 1);
            assert_eq!(other.show.len(), usize::from(!quiet));
            let steps = if quiet {
                desk.choose(|a| a.quiet = false)
            } else {
                desk.mute(NORTH, false)
            };
            assert_eq!(steps, Steps::default());
            assert_eq!(desk.unread(NORTH, 3).show.len(), 1);
        }
    }

    #[test]
    fn a_silenced_call_stays_there_without_ringing() {
        let mut desk = Desk::new();
        let steps = desk.ring(CallPhase::Ringing);
        let key = Key::Call(CallId::Theirs(7));
        assert_eq!(steps.show, [banner(key, "North", "Incoming call")]);
        assert!(rings(&desk.talks) && !silenced(&desk.talks) && !steps.sound);
        // Silence during the call takes away the banner and the sound, not the call.
        assert_eq!(desk.choose(|a| a.quiet = true).clear, [key]);
        assert!(!rings(&desk.talks) && silenced(&desk.talks));
        assert!(desk.talks.calls.live().is_some_and(|c| c.incoming()));
        desk.choose(|a| a.quiet = false);
        assert!(rings(&desk.talks));
        desk.mute(NORTH, true);
        assert!(!rings(&desk.talks) && silenced(&desk.talks));
        desk.mute(NORTH, false);
        desk.choose(|a| a.sounds = false);
        assert!(
            !rings(&desk.talks) && !silenced(&desk.talks),
            "only the sound is off"
        );
        desk.choose(|a| a.sounds = true);
        desk.ring(CallPhase::Talking);
        assert!(!rings(&desk.talks) && !silenced(&desk.talks));
    }

    #[test]
    fn banners_and_sounds_can_be_switched_off_separately() {
        let mut desk = Desk::new();
        desk.choose(|a| a.banners = false);
        let steps = desk.unread(NORTH, 1);
        assert!(steps.show.is_empty() && steps.sound && steps.nudge);
        desk.choose(|a| (a.banners, a.sounds) = (true, false));
        let steps = desk.unread(NORTH, 2);
        assert!(steps.show.len() == 1 && !steps.sound);
        assert_eq!(desk.choose(|a| a.banners = false).clear, [Key::Chat(NORTH)]);
    }

    #[test]
    fn a_friend_is_announced_after_a_real_absence_and_only_by_choice() {
        let online = Key::Online(NORTH);
        let mut desk = Desk::new();
        desk.talks.hear(Tell::Connection(Connection::Online));
        desk.chats[0].online_alert = true;
        // Everyone who is already there connects shortly after this user.
        assert_eq!(desk.all(Presence::Offline), Steps::default());
        assert_eq!(desk.all(Presence::Online), Steps::default());
        for _ in 0..3 {
            // An interruption is no absence, however often it happens.
            desk.all(Presence::Reconnecting);
            desk.now += AWAY / 2;
            assert_eq!(desk.all(Presence::Online), Steps::default());
        }
        desk.all(Presence::Reconnecting);
        desk.all(Presence::Offline);
        desk.now += AWAY;
        // Both return. Only one was asked for.
        let steps = desk.all(Presence::Online);
        assert_eq!(steps.show, [banner(online, "North", "Is connected now")]);
        assert!(steps.sound && !steps.nudge);
        assert_eq!(subject(&desk.talks, &online.id()), Some(online));
        assert_eq!(unread(&desk.talks), 0);
        assert_eq!(desk.step(), Steps::default(), "announced once");
        assert_eq!(desk.all(Presence::Reconnecting).clear, [online]);
        assert_eq!(desk.all(Presence::Online), Steps::default());
    }

    #[test]
    fn nobody_is_announced_against_the_other_choices_or_after_going_online() {
        let online = Key::Online(NORTH);
        let back = |change: fn(&mut Desk)| {
            let mut desk = Desk::new();
            desk.talks.hear(Tell::Connection(Connection::Online));
            desk.chats[0].online_alert = true;
            desk.all(Presence::Offline);
            desk.now += AWAY;
            change(&mut desk);
            let steps = desk.all(Presence::Online);
            (desk, steps)
        };
        let (mut desk, steps) = back(|_| ());
        assert_eq!(steps.show.len(), 1);
        // Reading the conversation or turning the choice off takes the banner away.
        desk.scene.watched = Some(NORTH);
        assert_eq!(desk.step().clear, [online]);
        desk.scene.watched = None;
        assert_eq!(desk.step(), Steps::default());
        let (mut desk, _) = back(|_| ());
        desk.chats[0].online_alert = false;
        assert_eq!(desk.all(Presence::Online).clear, [online]);
        for change in [
            |desk: &mut Desk| desk.chats[0].muted = true,
            |desk: &mut Desk| desk.talks.alerts.now.quiet = true,
            |desk: &mut Desk| desk.scene.watched = Some(NORTH),
            |desk: &mut Desk| desk.chats[0].bond = Bond::Removed,
            // The time while this user is offline says nothing about the friend.
            |desk: &mut Desk| {
                desk.talks.hear(Tell::Connection(Connection::Offline));
                desk.step();
                desk.now += AWAY;
                desk.step();
                desk.talks.hear(Tell::Connection(Connection::Online));
                desk.step();
            },
        ] {
            let (mut desk, steps) = back(change);
            assert_eq!(steps, Steps::default());
            (desk.chats[0].muted, desk.talks.alerts.now.quiet) = (false, false);
            assert_eq!(desk.all(Presence::Online), Steps::default(), "never later");
        }
    }

    #[test]
    fn messages_that_arrive_together_make_one_sound() {
        let mut desk = Desk::new();
        assert!(desk.unread(NORTH, 1).sound);
        desk.chats[1].unread = 1;
        desk.talks.hear(Tell::Chats(desk.chats.clone()));
        let steps = desk
            .watch
            .update(&desk.talks, desk.scene, desk.now + PAUSE / 2);
        assert!(steps.show.len() == 1 && !steps.sound);
        assert!(desk.unread(SOUTH, 2).sound);
    }

    #[test]
    fn a_banner_has_the_message_only_by_choice() {
        let mut desk = Desk::new();
        desk.says(NORTH, 1, "secret");
        assert_eq!(desk.unread(NORTH, 1).show[0].text, "New message");
        // A message from before the choice isn't kept anywhere.
        desk.choose(|a| a.previews = true);
        assert!(desk.talks.newest_text(NORTH).is_none());
        desk.says(NORTH, 2, "two\n lines\u{202e}\0");
        assert_eq!(desk.unread(NORTH, 2).show[0].text, "two lines");
        // A file has no text, and the text before it isn't news.
        let state = FileState::Saved(None);
        let name = FileName::new("map.pdf").unwrap();
        let body = Body::File {
            mine: false,
            name: name.clone(),
            size: 1,
            state,
        };
        let row = Row {
            id: RowId(3),
            at: None,
            quote: None,
            reactions: Default::default(),
            body,
        };
        desk.talks.hear(Tell::Row { chat: NORTH, row });
        // An earlier text comes again when somebody reacts to it.
        desk.says(NORTH, 2, "two lines");
        assert_eq!(desk.unread(NORTH, 3).show[0].text, "3 new messages");
        desk.talks.hear(Tell::FileOffer {
            chat: NORTH,
            offer: OfferId(1),
            name,
            size: 1,
        });
        let steps = desk.step();
        let file = banner(Key::File(NORTH), "North", "Wants to send you a file");
        assert_eq!(steps.show, [file], "beside the unread messages");
        assert_eq!(unread(&desk.talks), 4);
        desk.says(NORTH, 4, &"é".repeat(500));
        desk.says(NORTH, 2, "two lines");
        let text = desk.unread(NORTH, 4).show[0].text.clone();
        assert_eq!(text, format!("{}…", "é".repeat(EXCERPT)));
        let steps = desk.choose(|a| a.previews = false);
        assert_eq!(steps.clear, [Key::Chat(NORTH)], "its text is on the screen");
        assert!(desk.step().clear.is_empty());
        assert_eq!(desk.unread(NORTH, 5).show[0].text, "5 new messages");
    }

    #[test]
    fn a_picked_banner_leads_only_to_something_that_still_exists() {
        let desk = Desk::new();
        let id = |key: Key| key.id();
        assert_eq!(
            subject(&desk.talks, &id(Key::Chat(SOUTH))),
            Some(Key::Chat(SOUTH))
        );
        for gone in ["chat-9", "request-1", "call-7", "chat-", "", "chat-1x"] {
            assert_eq!(subject(&desk.talks, gone), None);
        }
    }
}
