//! Agent access through AgentHub. The worker owns the session and enforces
//! every permission. This state mirrors its reports and holds suggested drafts
//! until the user decides. A suggestion never enters the message box by itself.

use crate::app::{App, Item, Page, Pending, SETTLE, item, later};
use crate::link::{
    AgentAction, AgentCommand, AgentEvent, AgentGrant, AgentPermission, AgentPrompt, AgentState,
    Ask, Bond, Chat, ChatId,
};
use crate::talks::Talks;
use crate::windows::{Place, Which};
use crate::{AgentChat, AgentRequest, Agents as Panel, view};
use slint::{ComponentHandle, Global, Model};
use std::collections::HashMap;

/// Actions and permissions in the order of the controls on the settings page.
const ACTIONS: [AgentAction; 3] = [AgentAction::Read, AgentAction::Draft, AgentAction::Send];
const PERMISSIONS: [AgentPermission; 3] = [
    AgentPermission::Never,
    AgentPermission::Ask,
    AgentPermission::Always,
];

/// Index of Privacy in `Options.names`, and the page below it.
pub const PRIVACY: i32 = 5;
pub const PART: i32 = 7;

/// Names listed in a warning before the rest is only counted.
const NAMES: usize = 3;

#[derive(Default)]
pub struct Agents {
    /// Absent unless AgentHub manages this copy of Damson.
    state: Option<AgentState>,
    /// The code or request was visible long enough for a deliberate click.
    settled: bool,
    /// Counts what became visible, so an earlier wait cannot settle it.
    shown: u64,
    /// Hide an answered request until the worker withdraws it.
    answered: Option<u64>,
    drafts: HashMap<ChatId, String>,
    /// Chat whose suggestion was visible long enough, with that suggestion.
    draft_settled: Option<(ChatId, String)>,
    /// Chat with visible permissions on the settings page.
    open: Option<ChatId>,
    /// Window that had the focus when the request appeared.
    window: Option<Which>,
}

impl Agents {
    pub fn hear(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::State(state) => {
                let old = self.state.take().unwrap_or_default();
                if old.session != state.session || !state.connected {
                    self.drafts.clear();
                    self.open = None;
                }
                if (old.session, &old.code) != (state.session, &state.code) {
                    self.unsettle();
                }
                let request = |state: &AgentState| state.pending.as_ref().map(|p| p.request);
                if old.session != state.session || request(&old) != request(&state) {
                    self.unsettle();
                    (self.answered, self.window) = (None, None);
                }
                self.state = Some(state);
                // A lower permission also withdraws what is still undecided.
                let mut drafts = std::mem::take(&mut self.drafts);
                drafts.retain(|chat, _| self.may_draft(*chat));
                self.drafts = drafts;
            }
            AgentEvent::Draft { chat, text } => {
                if self.may_draft(chat) && !text.trim().is_empty() {
                    self.drafts.insert(chat, text);
                }
            }
        }
    }

    pub fn lose_core(&mut self) {
        *self = Self::default();
    }

    /// Wait again before accepting a click.
    fn unsettle(&mut self) {
        self.settled = false;
        self.shown += 1;
    }

    fn may_draft(&self, chat: ChatId) -> bool {
        self.permission(chat, AgentAction::Draft) != AgentPermission::Never
    }

    /// The state of a session that the user approved.
    fn linked(&self) -> Option<&AgentState> {
        self.state
            .as_ref()
            .filter(|s| s.connected && s.session != 0)
    }

    /// The state of a session that waits for the user to compare its code.
    fn waiting(&self) -> Option<&AgentState> {
        let waits = |s: &&AgentState| !s.connected && s.session != 0 && !s.code.is_empty();
        self.state.as_ref().filter(waits)
    }

    fn grant(&self, chat: ChatId) -> Option<&AgentGrant> {
        self.linked()?.grants.iter().find(|g| g.chat == chat)
    }

    fn permission(&self, chat: ChatId, action: AgentAction) -> AgentPermission {
        self.grant(chat)
            .map_or(AgentPermission::Never, |g| match action {
                AgentAction::Read => g.read,
                AgentAction::Draft => g.draft,
                AgentAction::Send => g.send,
            })
    }

    fn request(&self) -> Option<&AgentPrompt> {
        let request = self.linked()?.pending.as_ref();
        request.filter(|p| self.answered != Some(p.request))
    }

    /// The caller names the session whose code was visible.
    fn connect(&self, session: u64) -> Option<AgentCommand> {
        self.waiting()
            .filter(|s| s.session == session && self.settled)
            .map(|_| AgentCommand::Connect { session })
    }

    fn disconnect(&self) -> Option<AgentCommand> {
        let session = self.linked()?.session;
        Some(AgentCommand::Disconnect { session })
    }

    fn set(
        &self,
        chat: ChatId,
        action: AgentAction,
        permission: AgentPermission,
    ) -> Option<AgentCommand> {
        let session = self.linked()?.session;
        (self.permission(chat, action) != permission).then_some(AgentCommand::Set {
            session,
            chat,
            action,
            permission,
        })
    }

    /// Answer a request once.
    fn answer(&mut self, request: u64, allow: bool) -> Option<AgentCommand> {
        let session = self.linked()?.session;
        self.request().filter(|p| p.request == request)?;
        if !self.settled {
            return None;
        }
        self.answered = Some(request);
        Some(AgentCommand::Answer {
            session,
            request,
            allow,
        })
    }

    /// Whether a permission waiting for confirmation still has its session.
    pub fn still_open(&self, command: &AgentCommand) -> bool {
        let session = self.linked().map(|s| s.session);
        matches!(command, AgentCommand::Set { session: asked, .. } if session == Some(*asked))
    }

    fn draft(&self, chat: ChatId) -> Option<&str> {
        self.drafts.get(&chat).map(String::as_str)
    }

    /// A newer suggestion can replace the visible one just before a click.
    fn can_use(&self, chat: ChatId) -> bool {
        let settled = self.draft_settled.as_ref();
        settled.is_some_and(|(at, text)| *at == chat && self.draft(chat) == Some(text))
    }

    /// Chats with `action` allowed without a question once `chat` has it too.
    fn unasked(&self, talks: &Talks, action: AgentAction, chat: Option<ChatId>) -> Vec<String> {
        // The confirmation may abbreviate the list after the first few names.
        // Never omit the friend whose permission is changing.
        let selected = chat.and_then(|id| talks.chat(id));
        let existing = talks.chats.iter().filter(|c| {
            c.bond == Bond::Friend
                && Some(c.id) != chat
                && self.permission(c.id, action) == AgentPermission::Always
        });
        selected
            .into_iter()
            .chain(existing)
            .map(|c| c.name.clone())
            .collect()
    }
}

// A verified identity still needs a distinct label in the permission list.
fn distinct_friend(talks: &Talks, chat: ChatId) -> bool {
    talks
        .chat(chat)
        .is_some_and(|c| c.bond == Bond::Friend && !talks.has_namesake(c))
}

pub fn unambiguous(talks: &Talks, command: &AgentCommand) -> bool {
    matches!(command, AgentCommand::Set { chat, permission, .. }
        if *permission == AgentPermission::Never || distinct_friend(talks, *chat))
}

/// What has to be confirmed before agents may do something without asking.
/// Text from any readable chat can direct what an agent sends to any other.
fn warning(
    talks: &Talks,
    chat: &Chat,
    action: AgentAction,
    permission: AgentPermission,
) -> Option<(String, String)> {
    if permission != AgentPermission::Always || action == AgentAction::Draft {
        return None;
    }
    let agents = &talks.agents;
    let new = |wanted| (action == wanted).then_some(chat.id);
    let readers = agents.unasked(talks, AgentAction::Read, new(AgentAction::Read));
    let senders = agents.unasked(talks, AgentAction::Send, new(AgentAction::Send));
    let name = &chat.name;
    let reading = format!(
        "Agents can read the newest message when it is a text from {name}, including future texts. Their provider may \
         receive and keep it."
    );
    if !readers.is_empty() && !senders.is_empty() {
        let (from, to) = (names(&readers), names(&senders));
        let both = format!(
            "A text from {from} can then make an agent write to {to} in your name and pass on \
             what it has read. You won't see it first, and nothing marks it as written by an \
             agent."
        );
        return Some((
            "Read and send without asking?".into(),
            if action == AgentAction::Read {
                format!("{reading}\n\n{both}")
            } else {
                both
            },
        ));
    }
    // The headline has no room for a long name.
    Some(if action == AgentAction::Read {
        ("Read without asking?".into(), reading)
    } else {
        (
            "Send without asking?".into(),
            format!(
                "Agents can then write to {name} in your name until you disconnect. You won't \
                 see the texts first, and nothing marks them as written by an agent."
            ),
        )
    })
}

fn names(all: &[String]) -> String {
    let (shown, rest) = all.split_at(all.len().min(NAMES));
    match (shown, rest.len()) {
        ([name], 0) => name.clone(),
        ([start @ .., last], 0) => format!("{} or {last}", start.join(", ")),
        (_, 1) => format!("{} or 1 other friend", shown.join(", ")),
        (_, more) => format!("{} or {more} other friends", shown.join(", ")),
    }
}

fn used(times: u32) -> String {
    match times {
        0 => String::new(),
        1 => "Once so far".into(),
        times => format!("{times} times so far"),
    }
}

fn index(permission: AgentPermission) -> i32 {
    let at = PERMISSIONS.iter().position(|p| *p == permission);
    at.unwrap_or_default() as i32
}

fn summary(grant: &AgentGrant) -> String {
    let allowed = |wanted| {
        let mut names = Vec::new();
        for (name, permission) in [
            ("read", grant.read),
            ("draft", grant.draft),
            ("send", grant.send),
        ] {
            if permission == wanted {
                names.push(name);
            }
        }
        names.join(", ")
    };
    match (
        allowed(AgentPermission::Always),
        allowed(AgentPermission::Ask),
    ) {
        (always, ask) if always.is_empty() && ask.is_empty() => String::new(),
        (always, ask) if always.is_empty() => format!("Ask: {ask}"),
        (always, ask) if ask.is_empty() => format!("Always: {always}"),
        (always, ask) => format!("Always: {always}. Ask: {ask}"),
    }
}

/// Every friend, by name. The order must not follow new messages, or a row
/// could move away under the pointer.
fn chats(talks: &Talks) -> Vec<AgentChat> {
    let agents = &talks.agents;
    if agents.linked().is_none() {
        return Vec::new();
    }
    let friends = talks.chats.iter().filter(|c| c.bond == Bond::Friend);
    let mut friends: Vec<&Chat> = friends.collect();
    friends.sort_by_cached_key(|c| (c.name.to_lowercase(), c.id.0));
    let row = |chat: &Chat| {
        let grant = agents.grant(chat.id);
        let count = |of: fn(&AgentGrant) -> u32| used(grant.map_or(0, of)).into();
        let allowed = grant.map(summary).unwrap_or_default();
        AgentChat {
            id: view::chat_id(chat.id).into(),
            name: chat.name.as_str().into(),
            initial: view::initial(&chat.name).into(),
            face: chat.face,
            open: agents.open == Some(chat.id),
            ambiguous: talks.has_namesake(chat),
            // The handle has a purpose only while something is allowed.
            handle: grant
                .filter(|_| !allowed.is_empty())
                .map_or("", |g| &g.handle)
                .into(),
            summary: if allowed.is_empty() {
                "No access".into()
            } else {
                allowed.into()
            },
            read: index(agents.permission(chat.id, AgentAction::Read)),
            draft: index(agents.permission(chat.id, AgentAction::Draft)),
            send: index(agents.permission(chat.id, AgentAction::Send)),
            reads: count(|g| g.reads),
            drafts: count(|g| g.drafts),
            sends: count(|g| g.sends),
            limited: grant.is_some_and(|g| g.limited),
        }
    };
    friends.into_iter().map(row).collect()
}

fn request(talks: &Talks) -> Option<AgentRequest> {
    let prompt = talks.agents.request()?;
    let chat = talks.chat(prompt.chat)?;
    let name = &chat.name;
    let (title, what, action) = match prompt.action {
        AgentAction::Read => ("Text from", "An agent wants to read this", "Allow"),
        AgentAction::Draft => ("Draft for", "An agent suggests this", "Accept"),
        AgentAction::Send => ("Send to", "An agent wrote this", "Send"),
    };
    Some(AgentRequest {
        id: prompt.request.to_string().into(),
        name: name.as_str().into(),
        initial: view::initial(name).into(),
        face: chat.face,
        title: format!("{title} {name}").into(),
        what: what.into(),
        doubt: if talks.has_namesake(chat) {
            "Set a distinct nickname before allowing access.".into()
        } else {
            "".into()
        },
        text: prompt.text.as_str().into(),
        action: action.into(),
    })
}

impl App {
    fn panels(&self) -> [Panel<'_>; 2] {
        [Panel::get(&self.main), Panel::get(&self.chat)]
    }

    fn agent(&mut self, command: Option<AgentCommand>) {
        self.ask(command.map(Ask::Agent));
        self.show_agents();
    }

    pub fn connect_agents(&mut self, session: &str) {
        let session = session.parse().ok();
        let command = session.and_then(|session| self.talks.agents.connect(session));
        self.agent(command);
    }

    pub fn disconnect_agents(&mut self) {
        let command = self.talks.agents.disconnect();
        self.agent(command);
    }

    pub fn answer_agent(&mut self, request: &str, allow: bool) {
        // A queued click may arrive after an incoming call hid the approval.
        if crate::Call::get(&self.main).get_asks() {
            return;
        }
        let request = request.parse().ok();
        if allow
            && self
                .talks
                .agents
                .request()
                .is_none_or(|p| !distinct_friend(&self.talks, p.chat))
        {
            return;
        }
        let command = request.and_then(|request| self.talks.agents.answer(request, allow));
        self.agent(command);
    }

    /// Lower a permission at once. Confirm access that later needs no question.
    pub fn set_agent(&mut self, window: Which, id: &str, action: i32, permission: i32) {
        let at = |value: i32| usize::try_from(value).ok();
        let action = at(action).and_then(|i| ACTIONS.get(i)).copied();
        let permission = at(permission).and_then(|i| PERMISSIONS.get(i)).copied();
        let (Some(Item::Chat(id)), Some(action), Some(permission)) = (item(id), action, permission)
        else {
            return;
        };
        let Some(chat) = self.talks.chat(id).filter(|c| c.bond == Bond::Friend) else {
            return;
        };
        let Some(command) = self.talks.agents.set(id, action, permission) else {
            return;
        };
        if !unambiguous(&self.talks, &command) {
            return;
        }
        match warning(&self.talks, chat, action, permission) {
            Some((headline, text)) => {
                self.ask_first(window, &headline, &text, "Allow", Pending::Agent(command));
            }
            None => self.agent(Some(command)),
        }
    }

    pub fn unfold_agent(&mut self, id: &str) {
        let Some(Item::Chat(id)) = item(id) else {
            return;
        };
        let open = &mut self.talks.agents.open;
        *open = (*open != Some(id)).then_some(id);
        self.show_agents();
    }

    pub fn agent_settings(&mut self) {
        for options in self.options() {
            options.set_part(PART);
        }
        self.show_page(Page::Settings);
    }

    /// Move a suggestion into an empty message box. From there it is the user's
    /// own text, so it is stored like one and still needs to be sent.
    pub fn use_suggestion(&mut self) {
        self.keep_draft();
        let (Page::Talk, Some(chat)) = (self.page, self.current) else {
            return;
        };
        let talk = self.talks.talk(chat);
        if !talk.draft().is_empty() || talk.saving() || talk.parting() {
            return;
        }
        if !self.talks.agents.can_use(chat) {
            return;
        }
        if let Some(text) = self.talks.agents.drafts.remove(&chat) {
            self.talks.talk(chat).write(text);
            self.keep_soon();
            self.show_talk();
        }
        self.show_agents();
    }

    pub fn discard_suggestion(&mut self) {
        if let Some(chat) = self.current {
            self.talks.agents.drafts.remove(&chat);
            self.show_agents();
        }
    }

    /// Show a request in one window, like an incoming call.
    fn place_agent_request(&mut self) {
        let agents = &mut self.talks.agents;
        if agents.request().is_some() && agents.window.is_none() {
            agents.window = Some(self.focused.unwrap_or(Which::Main));
        }
        let there = self.place == Place::Outside && !self.chat.window().is_minimized();
        let apart = there && self.talks.agents.window == Some(Which::Chat);
        let [main, chat] = self.panels();
        main.set_here(!apart);
        chat.set_here(apart);
    }

    /// Accept clicks only after a new code or request was visible for a moment.
    fn settle_agents(&self) {
        let agents = &self.talks.agents;
        if agents.settled || (agents.waiting().is_none() && agents.request().is_none()) {
            return;
        }
        let shown = agents.shown;
        later(SETTLE, move |app| {
            if app.talks.agents.shown == shown {
                app.talks.agents.settled = true;
                app.show_agents();
            }
        });
    }

    /// The click that brings a window to the front can reach a button that was
    /// covered until then.
    pub fn uncover_agents(&mut self) {
        self.talks.agents.unsettle();
        self.settle_agents();
        self.show_agents();
    }

    /// Apply an event of the worker.
    pub fn hear_agents(&mut self) {
        self.withdraw_agent_question();
        self.settle_agents();
        self.show_agents();
    }

    /// Start the wait for the suggestion that is visible now.
    fn settle_suggestion(&self) {
        let agents = &self.talks.agents;
        let Some(chat) = self.current.filter(|chat| !agents.can_use(*chat)) else {
            return;
        };
        if let Some(seen) = agents.draft(chat).map(str::to_owned) {
            later(SETTLE, move |app| {
                if app.current == Some(chat) && app.talks.agents.draft(chat) == Some(&seen) {
                    app.talks.agents.draft_settled = Some((chat, seen));
                    app.show_agents();
                }
            });
        }
    }

    pub fn show_agents(&mut self) {
        self.place_agent_request();
        self.settle_suggestion();
        let agents = &self.talks.agents;
        let update = |rows: &slint::VecModel<AgentChat>, new: Vec<AgentChat>| {
            // Keep the controls of unchanged rows, including their focus.
            if rows.row_count() != new.len() || rows.iter().zip(&new).any(|(a, b)| a.id != b.id) {
                return rows.set_vec(new);
            }
            for (at, row) in new.into_iter().enumerate() {
                if rows.row_data(at).as_ref() != Some(&row) {
                    rows.set_row_data(at, row);
                }
            }
        };
        update(&self.agent_chats, chats(&self.talks));
        let request = request(&self.talks);
        if self.agent_requests.row_data(0) != request {
            // Recreate the controls so a click cannot reach the next request.
            self.agent_requests.set_vec(Vec::from_iter(request));
        }
        let waiting = agents.waiting();
        let session = waiting.map(|s| s.session.to_string()).unwrap_or_default();
        let code = waiting.map(|s| s.code.clone()).unwrap_or_default();
        let draft = self.current.and_then(|chat| agents.draft(chat));
        for panel in self.panels() {
            panel.set_managed(agents.state.is_some());
            panel.set_linked(agents.linked().is_some());
            panel.set_session(session.as_str().into());
            panel.set_code(code.as_str().into());
            panel.set_can_connect(agents.settled);
            panel.set_can_answer(agents.settled);
            panel.set_draft(draft.unwrap_or_default().into());
            panel.set_can_use(self.current.is_some_and(|chat| agents.can_use(chat)));
        }
    }
}

/// Bind the controls of one window.
pub fn connect(panel: &Panel, window: Which) {
    use crate::app::{soon, with_app};
    panel.on_connect(|session| soon(move |app| app.connect_agents(&session)));
    panel.on_disconnect(|| soon(App::disconnect_agents));
    panel.on_set(move |id, action, permission| {
        soon(move |app| app.set_agent(window, &id, action, permission));
    });
    panel.on_unfold(|id| soon(move |app| app.unfold_agent(&id)));
    panel.on_answer(|request, allow| soon(move |app| app.answer_agent(&request, allow)));
    panel.on_settings(|| soon(App::agent_settings));
    // The editor takes the focus right after this and needs the text in place.
    panel.on_use(|| with_app(App::use_suggestion));
    panel.on_discard(|| soon(App::discard_suggestion));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::{Presence, Route, Tell};
    use AgentAction::{Draft, Read, Send};
    use AgentPermission::{Always, Ask as Asks, Never};

    const ALEX: ChatId = ChatId(1);
    const SAM: ChatId = ChatId(2);

    fn friend(id: ChatId, name: &str, bond: Bond) -> Chat {
        Chat {
            id,
            name: name.into(),
            given: name.into(),
            bond,
            verified: false,
            muted: false,
            favorite: false,
            online_alert: false,
            note: String::new(),
            presence: Presence::Online,
            playing: None,
            status: String::new(),
            typing: false,
            plain: false,
            face: 0,
            unread: 0,
            route: Route::Ready,
        }
    }

    fn grant(chat: ChatId, read: AgentPermission, draft: AgentPermission) -> AgentGrant {
        AgentGrant {
            chat,
            handle: format!("handle-{}", chat.0),
            read,
            draft,
            send: Never,
            limited: false,
            reads: 0,
            drafts: 0,
            sends: 0,
        }
    }

    fn linked(grants: Vec<AgentGrant>) -> AgentState {
        AgentState {
            session: 7,
            connected: true,
            grants,
            ..AgentState::default()
        }
    }

    fn hear(talks: &mut Talks, state: AgentState) {
        let change = talks.hear(Tell::Agent(AgentEvent::State(state)));
        assert!(change.agents);
    }

    fn two_friends(grants: Vec<AgentGrant>) -> Talks {
        let mut talks = Talks::default();
        talks.hear(Tell::Chats(vec![
            friend(SAM, "Sam", Bond::Friend),
            friend(ALEX, "Alex", Bond::Friend),
            friend(ChatId(3), "Kim", Bond::Removed),
        ]));
        hear(&mut talks, linked(grants));
        talks
    }

    fn suggest(talks: &mut Talks, chat: ChatId, text: &str) {
        let text = text.into();
        talks.hear(Tell::Agent(AgentEvent::Draft { chat, text }));
    }

    fn asks(request: u64, action: AgentAction, text: &str) -> AgentState {
        AgentState {
            pending: Some(AgentPrompt {
                request,
                chat: ALEX,
                action,
                text: text.into(),
            }),
            ..linked(vec![])
        }
    }

    fn confirms(talks: &Talks, chat: ChatId, action: AgentAction) -> Option<String> {
        let chat = talks.chat(chat).unwrap();
        warning(talks, chat, action, Always).map(|(headline, text)| format!("{headline} {text}"))
    }

    #[test]
    fn a_code_is_accepted_only_for_the_session_that_showed_it() {
        let waiting = |session, code: &str| {
            AgentEvent::State(AgentState {
                session,
                code: code.into(),
                ..AgentState::default()
            })
        };
        let mut agents = Agents::default();
        assert!(agents.connect(0).is_none());
        agents.hear(waiting(0, ""));
        assert!(agents.connect(0).is_none() && agents.waiting().is_none());
        agents.hear(waiting(4, "1234"));
        assert!(agents.connect(4).is_none(), "the code just appeared");
        agents.settled = true;
        assert!(agents.connect(5).is_none());
        assert!(matches!(
            agents.connect(4),
            Some(AgentCommand::Connect { session: 4 })
        ));
        // The same code again is no reason to wait.
        agents.hear(waiting(4, "1234"));
        assert!(agents.connect(4).is_some());
        agents.hear(waiting(4, "5678"));
        assert!(agents.connect(4).is_none());
        agents.settled = true;
        agents.hear(waiting(5, "5678"));
        assert!(agents.connect(5).is_none());
        // An approved session has no code left to accept.
        agents.hear(AgentEvent::State(linked(vec![])));
        agents.settled = true;
        assert!(agents.connect(7).is_none());
    }

    #[test]
    fn permissions_start_at_never_and_only_changes_are_sent() {
        let talks = two_friends(vec![grant(ALEX, Asks, Never)]);
        let agents = &talks.agents;
        assert!(agents.set(ALEX, Read, Asks).is_none());
        assert!(agents.set(SAM, Send, Never).is_none());
        assert!(matches!(
            agents.set(SAM, Send, Asks),
            Some(AgentCommand::Set {
                session: 7,
                chat: SAM,
                action: Send,
                permission: Asks
            })
        ));
        assert!(Agents::default().set(ALEX, Read, Asks).is_none());
    }

    #[test]
    fn a_request_is_answered_once_and_never_for_another_one() {
        let mut talks = two_friends(vec![]);
        hear(&mut talks, asks(1, Send, "Hello"));
        assert!(talks.agents.answer(1, true).is_none(), "it just appeared");
        talks.agents.settled = true;
        assert!(talks.agents.answer(2, true).is_none());
        assert_eq!(request(&talks).unwrap().text, "Hello");
        // Other changes of the state keep the controls usable.
        hear(&mut talks, asks(1, Send, "Hello"));
        assert!(matches!(
            talks.agents.answer(1, true),
            Some(AgentCommand::Answer {
                session: 7,
                request: 1,
                allow: true
            })
        ));
        assert!(talks.agents.answer(1, false).is_none());
        // The worker may report other changes before it withdraws the request.
        hear(&mut talks, asks(1, Send, "Hello"));
        assert!(request(&talks).is_none());
        hear(&mut talks, asks(2, Send, "Something else"));
        assert!(request(&talks).is_some());
        assert!(talks.agents.answer(2, true).is_none(), "it just appeared");
        hear(&mut talks, linked(vec![]));
        talks.agents.settled = true;
        assert!(talks.agents.answer(2, true).is_none());
    }

    #[test]
    fn matching_names_allow_revocation_but_prevent_new_access() {
        let mut talks = two_friends(vec![grant(ALEX, Asks, Never)]);
        let grant = talks.agents.set(ALEX, Send, Always).unwrap();
        let revoke = talks.agents.set(ALEX, Read, Never).unwrap();
        assert!(unambiguous(&talks, &grant));
        let mut alex = friend(ALEX, "Alex", Bond::Friend);
        alex.verified = true;
        talks.hear(Tell::Chats(vec![alex, friend(SAM, "alex", Bond::Friend)]));
        assert!(chats(&talks).iter().all(|c| c.ambiguous));
        assert!(!unambiguous(&talks, &grant));
        assert!(unambiguous(&talks, &revoke));
    }

    #[test]
    fn a_request_shows_the_text_and_points_out_a_shared_name() {
        let mut talks = two_friends(vec![]);
        let text = "First line\n\nLast line ";
        hear(&mut talks, asks(1, Read, text));
        let shown = request(&talks).unwrap();
        assert_eq!((shown.text.as_str(), shown.doubt.as_str()), (text, ""));
        talks.hear(Tell::Chats(vec![
            friend(ALEX, "Alex", Bond::Friend),
            friend(SAM, "alex", Bond::Friend),
        ]));
        assert!(!request(&talks).unwrap().doubt.is_empty());
        // Nothing can be shown for a chat that isn't known yet.
        talks.hear(Tell::Chats(vec![]));
        assert!(request(&talks).is_none());
    }

    #[test]
    fn a_suggestion_ends_with_its_permission_or_session() {
        let allowed = || vec![grant(ALEX, Never, Asks), grant(SAM, Never, Always)];
        let mut talks = two_friends(allowed());
        suggest(&mut talks, ALEX, "Old");
        suggest(&mut talks, ALEX, "New");
        suggest(&mut talks, SAM, "For Sam");
        suggest(&mut talks, SAM, " \n");
        hear(&mut talks, linked(allowed()));
        assert_eq!(talks.agents.draft(ALEX), Some("New"));
        assert_eq!(talks.agents.draft(SAM), Some("For Sam"));
        assert_eq!(talks.talk(ALEX).draft(), "", "it stays out of the editor");
        hear(&mut talks, linked(vec![grant(SAM, Never, Always)]));
        assert_eq!(talks.agents.draft(ALEX), None);
        suggest(&mut talks, ALEX, "Too late");
        assert_eq!(talks.agents.draft(ALEX), None);
        let next = AgentState {
            session: 8,
            ..linked(allowed())
        };
        hear(&mut talks, next);
        assert_eq!(talks.agents.draft(SAM), None);
        suggest(&mut talks, SAM, "Again");
        hear(&mut talks, AgentState::default());
        assert_eq!(talks.agents.draft(SAM), None);
    }

    #[test]
    fn unattended_reading_and_sending_is_confirmed_across_chats() {
        let talks = two_friends(vec![grant(SAM, Never, Always)]);
        let read = confirms(&talks, ALEX, Read).unwrap();
        assert!(
            read.contains("text from Alex") && read.contains("future") && read.contains("provider")
        );
        assert!(confirms(&talks, ALEX, Draft).is_none());
        let alone = confirms(&talks, ALEX, Send).unwrap();
        assert!(alone.contains("write to Alex"));

        let talks = two_friends(vec![grant(SAM, Always, Never)]);
        let both = confirms(&talks, ALEX, Send).unwrap();
        assert!(both.contains("from Sam ") && both.contains("to Alex "));

        let sends = AgentGrant {
            send: Always,
            ..grant(SAM, Never, Never)
        };
        let talks = two_friends(vec![sends]);
        let both = confirms(&talks, ALEX, Read).unwrap();
        assert!(both.contains("from Alex ") && both.contains("to Sam "));
        let alex = talks.chat(ALEX).unwrap();
        assert!(warning(&talks, alex, Read, Asks).is_none());
        assert!(warning(&talks, alex, Send, Never).is_none());
    }

    #[test]
    fn a_confirmation_ends_with_its_session() {
        let mut talks = two_friends(vec![]);
        let command = talks.agents.set(ALEX, Send, Always).unwrap();
        assert!(talks.agents.still_open(&command));
        hear(&mut talks, AgentState::default());
        assert!(!talks.agents.still_open(&command));
    }

    #[test]
    fn only_friends_are_listed_and_a_handle_needs_access() {
        let mut talks = two_friends(vec![
            grant(ALEX, Never, Never),
            AgentGrant {
                reads: 2,
                ..grant(SAM, Asks, Always)
            },
        ]);
        let rows = chats(&talks);
        let names: Vec<_> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Alex", "Sam"]);
        assert_eq!(
            (rows[0].summary.as_str(), rows[0].handle.as_str()),
            ("No access", "")
        );
        assert_eq!(rows[1].summary, "Always: draft. Ask: read");
        assert_eq!(rows[1].handle, "handle-2");
        assert_eq!((rows[1].read, rows[1].draft, rows[1].send), (1, 2, 0));
        assert_eq!(
            (rows[1].reads.as_str(), rows[1].sends.as_str()),
            ("2 times so far", "")
        );
        hear(&mut talks, AgentState::default());
        assert!(chats(&talks).is_empty());
    }

    #[test]
    fn the_new_recipient_is_named_even_when_the_list_is_abbreviated() {
        let grants = (1..=4)
            .map(|n| AgentGrant {
                send: Always,
                ..grant(ChatId(n), Always, Never)
            })
            .collect();
        let mut talks = two_friends(grants);
        let friends = (1..=5)
            .map(|n| friend(ChatId(n), &format!("Friend {n}"), Bond::Friend))
            .collect();
        talks.hear(Tell::Chats(friends));
        let last = talks.chats.last().unwrap();
        let message = confirms(&talks, last.id, Send).unwrap();
        assert!(message.contains(&format!("to {}", last.name)));
    }

    #[test]
    fn long_lists_of_names_are_counted() {
        let list = |count: usize| {
            let all: Vec<String> = (1..=count).map(|i| format!("F{i}")).collect();
            names(&all)
        };
        assert_eq!(list(1), "F1");
        assert_eq!(list(3), "F1, F2 or F3");
        assert_eq!(list(4), "F1, F2, F3 or 1 other friend");
        assert_eq!(list(9), "F1, F2, F3 or 6 other friends");
    }

    #[test]
    fn a_stopped_worker_leaves_no_access_on_the_screen() {
        let mut talks = two_friends(vec![grant(ALEX, Never, Always)]);
        suggest(&mut talks, ALEX, "Hello");
        talks.lose_core();
        assert!(talks.agents.state.is_none() && talks.agents.draft(ALEX).is_none());
    }
}
