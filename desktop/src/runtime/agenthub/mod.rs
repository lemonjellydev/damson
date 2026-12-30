//! Profile-scoped authority for the local AgentHub session. Only the profile
//! worker resolves chat handles, inspects history and writes to the outbox.
pub(in crate::runtime) mod ipc;
mod mcp;
pub(crate) use ipc::{Instance, command, managed};

use super::{Ask, Bond, ChatId, Key, Tell, Ticket, Worker, vault};
use crate::link::{
    AgentAction, AgentCommand, AgentEvent, AgentGrant, AgentPermission, AgentPrompt, AgentState,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

const LINK_TIME: Duration = Duration::from_secs(60);
const APPROVAL_TIME: Duration = Duration::from_secs(40);
const AFTER_APPROVAL: Duration = Duration::from_secs(2);
const AFTER_DISMISSAL: Duration = Duration::from_secs(10);
const TEXT_LIMIT: usize = 2048;
const SEND_LIMIT: usize = 5;

/// Invalidated on the UI side, even if a storage operation has the worker
/// occupied. Serialize the epoch change with submission to the worker queue.
#[derive(Clone, Default)]
pub(crate) struct Authority(Arc<Mutex<Barrier>>);

#[derive(Default)]
struct Barrier {
    current: Arc<()>,
    held: usize,
}

impl Authority {
    fn changes(ask: &Ask) -> bool {
        use crate::link::Management;
        matches!(
            ask,
            Ask::Agent(AgentCommand::Set { .. } | AgentCommand::Disconnect { .. })
                | Ask::Manage {
                    change: Management::Remove | Management::Block,
                    ..
                }
                | Ask::Shutdown
        )
    }

    /// The UI can have a backlog before the command reaches the worker channel.
    pub(crate) fn hold(&self, ask: &Ask) {
        if Self::changes(ask)
            && let Ok(mut barrier) = self.0.lock()
        {
            barrier.current = Arc::new(());
            barrier.held = barrier.held.saturating_add(1);
        }
    }

    pub(super) fn submit(
        &self,
        ask: Ask,
        enqueue: impl FnOnce(Ask) -> Result<(), ()>,
    ) -> Result<(), ()> {
        if !Self::changes(&ask) {
            return enqueue(ask);
        }
        let mut barrier = self.0.lock().map_err(|_| ())?;
        barrier.current = Arc::new(());
        barrier.held = barrier.held.max(1);
        enqueue(ask)?;
        barrier.held -= 1;
        Ok(())
    }

    fn snapshot(&self) -> Weak<()> {
        match self.0.lock() {
            Ok(b) if b.held == 0 => Arc::downgrade(&b.current),
            _ => Weak::new(),
        }
    }
}

enum Tool {
    Link,
    Message {
        handle: String,
        action: AgentAction,
        text: String,
    },
}

// Dropping the connection invalidates every copy, including outstanding
// worker commands. The reply channel lives only for the current tool call.
struct Call {
    authorization: Weak<()>,
    connection: Weak<()>,
    tool: Tool,
    until: Instant,
    reply: Mutex<Option<oneshot::Sender<Reply>>>,
}

#[derive(Clone)]
pub(crate) struct Request(Arc<Call>);

impl PartialEq for Request {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for Request {}

pub(super) enum Reply {
    Code(String),
    Read(String, Weak<()>),
    Draft,
    Queued,
    Unconfirmed,
    Denied,
}

impl Request {
    fn new(
        connection: &Arc<()>,
        authorization: Weak<()>,
        tool: Tool,
    ) -> (Self, oneshot::Receiver<Reply>) {
        let (tx, rx) = oneshot::channel();
        (
            Self(Arc::new(Call {
                authorization,
                connection: Arc::downgrade(connection),
                tool,
                until: Instant::now() + APPROVAL_TIME,
                reply: Mutex::new(Some(tx)),
            })),
            rx,
        )
    }

    fn live(&self) -> bool {
        self.0.authorization.strong_count() != 0
            && self.0.connection.strong_count() != 0
            && Instant::now() < self.0.until
            && self
                .0
                .reply
                .lock()
                .is_ok_and(|tx| tx.as_ref().is_some_and(|s| !s.is_closed()))
    }

    fn answer(&self, reply: Reply) {
        if let Ok(mut tx) = self.0.reply.lock()
            && let Some(s) = tx.take()
        {
            let _ = s.send(reply);
        }
    }
}

struct Pending {
    request: Request,
    prompt: AgentPrompt,
    row: Option<Key>,
}

#[derive(Default)]
pub(super) struct Access {
    connection: Weak<()>,
    // Changing the policy also withdraws answers still waiting for the writer.
    policy: Arc<()>,
    state: AgentState,
    deadline: Option<Instant>,
    pending: Option<Pending>,
    sent: VecDeque<Instant>,
    next_prompt: Option<Instant>,
}

impl Access {
    fn cancel(&mut self) {
        self.policy = Arc::new(());
        if let Some(p) = self.pending.take() {
            self.decline(p);
        }
    }

    fn decline(&mut self, pending: Pending) {
        // Start the delay when the card disappears, even after a timeout.
        self.next_prompt = Some(Instant::now() + AFTER_DISMISSAL);
        pending.request.answer(Reply::Denied);
    }

    fn expire_pending(&mut self) -> bool {
        if self.pending.as_ref().is_some_and(|p| !p.request.live()) {
            self.cancel();
            return true;
        }
        false
    }

    fn clear(&mut self) {
        self.cancel();
        self.connection = Weak::new();
        self.state = AgentState::default();
        self.deadline = None;
    }

    fn current(&self, session: u64) -> bool {
        session != 0
            && session == self.state.session
            && self.connection.strong_count() > 0
            && self.deadline.is_none_or(|t| t > Instant::now())
    }

    fn permission(&self, chat: ChatId, action: AgentAction) -> AgentPermission {
        use AgentAction::*;
        self.state
            .grants
            .iter()
            .find(|g| g.chat == chat)
            .map_or(AgentPermission::Never, |g| match action {
                Read => g.read,
                Draft => g.draft,
                Send => g.send,
            })
    }

    fn set(&mut self, chat: ChatId, action: AgentAction, permission: AgentPermission) {
        use AgentPermission::Never;
        self.cancel();
        let grants = &mut self.state.grants;
        if !grants.iter().any(|g| g.chat == chat) {
            let Ok(bytes) = vault::random::<12>() else {
                return;
            };
            grants.push(AgentGrant {
                chat,
                handle: vault::hex(&bytes),
                read: Never,
                draft: Never,
                send: Never,
                limited: false,
                reads: 0,
                drafts: 0,
                sends: 0,
            });
        }
        let Some(g) = grants.iter_mut().find(|g| g.chat == chat) else {
            return;
        };
        match action {
            AgentAction::Read => g.read = permission,
            AgentAction::Draft => g.draft = permission,
            AgentAction::Send => {
                g.send = permission;
                g.limited = false;
            }
        }
        grants.retain(|g| g.read != Never || g.draft != Never || g.send != Never);
    }

    fn limit_sends(&mut self) {
        let now = Instant::now();
        self.sent
            .retain(|t| now.duration_since(*t) < Duration::from_secs(60));
        if self.sent.len() >= SEND_LIMIT {
            for g in &mut self.state.grants {
                if g.send == AgentPermission::Always {
                    g.send = AgentPermission::Ask;
                    g.limited = true;
                }
            }
        }
    }
}

fn suitable(text: &str) -> bool {
    !text.trim().is_empty()
        && text.len() <= TEXT_LIMIT
        && !text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        && !hides_text(text)
}

/// Whether the text contains characters that a prompt cannot show. An agent
/// still reads them, so approval of the visible text would not cover them.
/// Joiners and the two presentation selectors belong to emoji and some
/// scripts. Allow them one at a time, because a sequence can encode any text.
fn hides_text(text: &str) -> bool {
    let joins = |c| matches!(c, '\u{200c}' | '\u{200d}' | '\u{fe0e}' | '\u{fe0f}');
    let mut before = None;
    text.chars().any(|c| {
        let last = before.replace(c);
        match c {
            // An emoji with a presentation selector can be joined to the next one.
            '\u{200d}' if last == Some('\u{fe0f}') => false,
            c if joins(c) => last.is_none_or(joins),
            c => crate::link::invisible(c),
        }
    })
}

fn identifier() -> Option<u64> {
    Some(u64::from_be_bytes(vault::random().ok()?).max(1))
}

impl Worker<'_> {
    pub(super) fn agent_state(&self) {
        let mut state = self.access.state.clone();
        state.pending = self.access.pending.as_ref().map(|p| p.prompt.clone());
        self.out.emit(Tell::Agent(AgentEvent::State(state)));
    }

    pub(super) fn expire_access(&mut self) -> Duration {
        let a = &mut self.access;
        if a.state.session == 0 {
            return Duration::MAX;
        }
        if !a.current(a.state.session) {
            a.clear();
            self.agent_state();
            return Duration::MAX;
        }
        if a.expire_pending() {
            self.agent_state();
        }
        // Only a connected Hub needs a disconnect check while the profile is idle.
        Duration::from_millis(250)
    }

    pub(super) fn revoke_agent(&mut self, chat: ChatId) {
        if self.access.state.grants.iter().any(|g| g.chat == chat) {
            self.access.cancel();
            self.access.state.grants.retain(|g| g.chat != chat);
            self.agent_state();
        }
    }

    fn approved_friend(&self, chat: ChatId) -> bool {
        self.profile
            .friends()
            .get(chat.0 as usize)
            .is_some_and(|f| f.bond == Some(Bond::Friend))
    }

    pub(super) fn agent_command(&mut self, command: AgentCommand) {
        let a = &mut self.access;
        match command {
            AgentCommand::Connect { session } if a.current(session) && !a.state.connected => {
                a.state.connected = true;
                a.state.code.clear();
                a.deadline = None;
            }
            AgentCommand::Disconnect { session } if a.current(session) => a.clear(),
            AgentCommand::Set {
                session,
                chat,
                action,
                permission,
            } if a.current(session) && a.state.connected => {
                if !self.approved_friend(chat) {
                    return;
                }
                self.access.set(chat, action, permission);
                self.access.limit_sends();
            }
            AgentCommand::Answer {
                session,
                request,
                allow,
            } if a.current(session) && a.state.connected => {
                let Some(p) = a.pending.take_if(|p| p.prompt.request == request) else {
                    return;
                };
                if allow && p.request.live() {
                    a.next_prompt = Some(Instant::now() + AFTER_APPROVAL);
                    self.complete_agent(p, AgentPermission::Ask);
                } else {
                    a.decline(p);
                }
            }
            _ => return,
        }
        self.agent_state();
    }

    pub(super) fn agent_request(&mut self, request: Request) {
        self.expire_access();
        if !self.prepare_agent(&request) {
            request.answer(Reply::Denied);
        }
    }

    fn prepare_agent(&mut self, request: &Request) -> bool {
        if !request.live() || self.access.pending.is_some() {
            return false;
        }
        let a = &mut self.access;
        let Tool::Message {
            handle,
            action,
            text,
        } = &request.0.tool
        else {
            if a.state.session != 0 {
                if a.connection.ptr_eq(&request.0.connection) && !a.state.connected {
                    request.answer(Reply::Code(a.state.code.clone()));
                    return true;
                }
                return false;
            }
            let (Some(session), Ok(code)) = (identifier(), vault::random::<5>()) else {
                return false;
            };
            a.connection = request.0.connection.clone();
            a.state.session = session;
            a.state.code = vault::hex(&code);
            a.deadline = Some(Instant::now() + LINK_TIME);
            request.answer(Reply::Code(a.state.code.clone()));
            self.agent_state();
            return true;
        };
        if !a.state.connected
            || !a.current(a.state.session)
            || !a.connection.ptr_eq(&request.0.connection)
        {
            return false;
        }
        let Some(chat) = a
            .state
            .grants
            .iter()
            .find(|g| g.handle == *handle)
            .map(|g| g.chat)
        else {
            return false;
        };
        let permission = a.permission(chat, *action);
        if permission == AgentPermission::Never || !self.approved_friend(chat) {
            return false;
        }
        let (row, text) = if *action == AgentAction::Read {
            let peer = self.profile.friend(chat).peer;
            let Ok(mut page) = self.profile.history.ordered_page(peer, None) else {
                return false;
            };
            let Some((_, Ok(entry))) = page.rows.pop() else {
                return false;
            };
            let (Key::Incoming(_), Some(text)) = (entry.key, entry.text()) else {
                return false;
            };
            (Some(entry.key), text.to_owned())
        } else {
            (None, text.clone())
        };
        if !suitable(&text) {
            return false;
        }
        let Some(id) = identifier() else { return false };
        let p = Pending {
            request: request.clone(),
            row,
            prompt: AgentPrompt {
                request: id,
                chat,
                action: *action,
                text,
            },
        };
        if permission == AgentPermission::Ask {
            let now = Instant::now();
            if self.access.next_prompt.is_some_and(|t| t > now) {
                return false;
            }
            self.access.pending = Some(p);
        } else {
            self.complete_agent(p, permission);
        }
        self.agent_state();
        true
    }

    /// Queue text for an agent. `allowed` runs after all writes, directly before the
    /// commit. A withdrawal it notices rolls back every write, so nothing was queued.
    /// A later withdrawal applies to the next request.
    pub(super) fn agent_send(
        &mut self,
        chat: ChatId,
        text: String,
        allowed: impl FnOnce() -> bool,
    ) -> Reply {
        let mut withdrawn = false;
        let queued = self.submit_text(chat, Ticket(0), text, None, || {
            withdrawn = !allowed();
            !withdrawn
        });
        match (queued, withdrawn) {
            (true, _) => Reply::Queued,
            (false, true) => Reply::Denied,
            (false, false) => Reply::Unconfirmed,
        }
    }

    fn complete_agent(&mut self, p: Pending, required: AgentPermission) {
        let AgentPrompt {
            chat, action, text, ..
        } = p.prompt;
        let a = &self.access;
        if !self.approved_friend(chat)
            || !a.current(a.state.session)
            || !a.state.connected
            || !a.connection.ptr_eq(&p.request.0.connection)
            || a.permission(chat, action) != required
            || !p.request.live()
        {
            p.request.answer(Reply::Denied);
            return;
        }
        let reply = match action {
            AgentAction::Read => {
                // A new arrival cannot substitute for the row shown in the prompt.
                if !p.row.is_some_and(|key| {
                    self.profile
                        .history
                        .locate(key)
                        .is_ok_and(|r| r.is_some_and(|(_, e)| e.text() == Some(&text)))
                }) || !p.request.live()
                {
                    p.request.answer(Reply::Denied);
                    return;
                }
                Reply::Read(text, Arc::downgrade(&a.policy))
            }
            AgentAction::Draft => {
                self.out.emit(Tell::Agent(AgentEvent::Draft { chat, text }));
                Reply::Draft
            }
            AgentAction::Send => {
                let reply = self.agent_send(chat, text, || p.request.live());
                if !matches!(reply, Reply::Queued) {
                    p.request.answer(reply);
                    return;
                }
                if required == AgentPermission::Always {
                    self.access.sent.push_back(Instant::now());
                    self.access.limit_sends();
                }
                Reply::Queued
            }
        };
        if let Some(g) = self.access.state.grants.iter_mut().find(|g| g.chat == chat) {
            let count = match action {
                AgentAction::Read => &mut g.reads,
                AgentAction::Draft => &mut g.drafts,
                AgentAction::Send => &mut g.sends,
            };
            *count = count.saturating_add(1);
        }
        p.request.answer(reply);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unanswered_prompt_delays_the_next_request_from_expiry() {
        let connection = Arc::new(());
        let authority = Arc::new(());
        let (mut request, mut reply) = Request::new(
            &connection,
            Arc::downgrade(&authority),
            Tool::Message {
                handle: "1".repeat(24),
                action: AgentAction::Send,
                text: "Hello".into(),
            },
        );
        let now = Instant::now();
        Arc::get_mut(&mut request.0).unwrap().until = now;
        let mut access = Access {
            pending: Some(Pending {
                request,
                row: None,
                prompt: AgentPrompt {
                    request: 1,
                    chat: ChatId(0),
                    action: AgentAction::Send,
                    text: "Hello".into(),
                },
            }),
            ..Access::default()
        };
        assert!(access.expire_pending());
        assert!(matches!(reply.try_recv(), Ok(Reply::Denied)));
        let next = access.next_prompt.unwrap();
        assert!(next >= now + Duration::from_secs(10));
        assert!(!access.expire_pending());
        assert_eq!(access.next_prompt, Some(next));
    }

    #[test]
    fn a_prompt_shows_everything_an_agent_would_read() {
        for text in [
            "Plain text,\n\twith a second line",
            // An eye in a speech bubble, a family and a heart
            "\u{1f441}\u{fe0f}\u{200d}\u{1f5e8}\u{fe0f}",
            "\u{1f469}\u{200d}\u{1f469}\u{200d}\u{1f467} \u{2764}\u{fe0f}",
            // A Persian verb with a non-joiner
            "\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}",
        ] {
            assert!(suitable(text), "{text:?}");
        }
        for hidden in [
            "\u{0}",
            "\u{ad}",
            "\u{200b}",
            "\u{200c}\u{200d}",
            "\u{200d}\u{fe0f}\u{200d}",
            "\u{2028}",
            "\u{202e}",
            "\u{2062}",
            "\u{2066}",
            "\u{3164}",
            "\u{fe00}",
            "\u{fe0f}\u{fe0e}",
            "\u{feff}",
            "\u{e0061}",
            "\u{e0101}",
        ] {
            assert!(!suitable(&format!("Nice weather{hidden}")), "{hidden:?}");
        }
        // A joiner has nothing to join at the start.
        assert!(!suitable("\u{200d}Nice weather"));
    }
}
