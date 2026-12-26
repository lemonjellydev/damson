//! What the program knows and how it gets onto the screen: my profile, chats, conversations, adding
//! friends and settings.

use crate::calls::Stage;
use crate::choose;
use crate::link::ManageProblem::DurabilityUnknown;
use crate::link::{
    Answered, Ask, Bond, CallEnd, ChatId, Device, FileAnswer, Layout, Management, OfferId, Profile,
    ProfileId, RequestId, RequestMatch, RowId, Tell,
};
use crate::runtime::{self, Handle};
use crate::talks::{Change, Compared, Finding, Joining, Talks, too_long};
use crate::windows::{Drag, Place, Which, center, show_scale};
use crate::{
    CallItem, ChatItem, ChatWindow, Invite, Line, Lookup, MainWindow, Mine, Options, Person,
    ProfileItem, Question, Skin, Start, Talk, Tip, clock, view,
};
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::window::WindowLevel;
use slint::{ComponentHandle, Global, Model, ModelRc, VecModel};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

/// How long core may take to save and disconnect before the program ends anyway.
const ENDING: Duration = Duration::from_secs(10);

/// Between two tries to reach core while it is busy.
const BUSY: Duration = Duration::from_millis(50);

/// How long a changed draft can wait until core keeps it.
const KEEP: Duration = Duration::from_secs(2);

/// How long quitting waits for core to keep the drafts, before it asks.
const PATIENCE: Duration = Duration::from_secs(2);

/// A pause in typing after which core looks for the text.
const PAUSE: Duration = Duration::from_millis(250);

/// How long a button that appeared by itself has to be there before it takes a click.
const SETTLE: Duration = Duration::from_millis(700);

/// How long the strip says that a friend hung up.
const GOODBYE: Duration = Duration::from_secs(4);

/// How long closing the microphone can take before the strip says so.
const LINGER: Duration = Duration::from_millis(400);

/// What the chat side shows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Page {
    /// Without any chat, this is the page for adding a friend.
    Talk,
    Search,
    Add,
    Request(RequestId),
    Settings,
}

/// A row of the list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Item {
    Chat(ChatId),
    Request(RequestId),
}

/// Reads the ID that `view::list` gave a row.
pub fn item(id: &str) -> Option<Item> {
    let number = |id: &str| id.parse().ok();
    match id.split_at_checked(1)? {
        ("c", id) => number(id).map(|id| Item::Chat(ChatId(id))),
        ("r", id) => number(id).map(|id| Item::Request(RequestId(id))),
        _ => None,
    }
}

pub struct App {
    pub main: MainWindow,
    pub chat: ChatWindow,
    pub list: Rc<VecModel<ChatItem>>,
    pub lines: Rc<VecModel<Line>>,
    /// The strip for a call, or nothing.
    pub calls: Rc<VecModel<CallItem>>,
    pub(crate) core: Handle,
    /// What core hasn't taken yet, in order.
    asks: VecDeque<Ask>,
    /// Core has ended by itself. Nothing can be saved or sent anymore.
    broken: bool,
    /// The program is about to end, at this time at the latest.
    ending: Option<Instant>,
    /// It ends as soon as core has the drafts.
    leaving: bool,
    /// Drafts are handed over soon.
    keeping: bool,
    pub talks: Talks,
    /// The conversation that is open, or that comes back after another page.
    pub current: Option<ChatId>,
    pub page: Page,
    /// The conversation whose lines are in the list.
    pub listed: Option<ChatId>,
    /// The friend on the card, and the window it is in.
    pub looking: Option<(ChatId, Which)>,
    /// What a window asks about a friend before it is done.
    asked: Option<(Which, ChatId, Management)>,
    find: String,
    /// How often the text to look for in the chat has changed.
    typed: u64,
    /// The window that has the keyboard.
    pub focused: Option<Which>,
    /// The expiry of my code is counted down on the screen.
    counting: bool,
    pub place: Place,
    /// Size of the split chat at 100% scaling, for the next time it joins.
    pub chat_size: (f32, f32),
    /// Files that are held over a window with the mouse.
    held: Option<(Which, usize)>,
    /// The system is asking me for a file or a folder.
    choosing: bool,
    /// Last known place of the pointer on the screen.
    pub pointer: (i32, i32),
    pub drag: Option<Drag>,
    /// The dragged chat sits at its place beside the list and joins when it is let go.
    pub snapped: bool,
    newest: i32,
    grown: i32,
}

impl App {
    pub fn new(
        main: MainWindow,
        chat: ChatWindow,
        list: Rc<VecModel<ChatItem>>,
        lines: Rc<VecModel<Line>>,
        core: Handle,
    ) -> Self {
        Self {
            main,
            chat,
            list,
            lines,
            calls: Rc::default(),
            core,
            asks: VecDeque::new(),
            broken: false,
            ending: None,
            leaving: false,
            keeping: false,
            talks: Talks::default(),
            current: None,
            page: Page::Talk,
            listed: None,
            looking: None,
            asked: None,
            find: String::new(),
            typed: 0,
            focused: None,
            counting: false,
            place: Place::Inside,
            chat_size: (614.0, 620.0),
            held: None,
            choosing: false,
            pointer: (0, 0),
            drag: None,
            snapped: false,
            newest: 0,
            grown: 0,
        }
    }
}

thread_local! {
    pub static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

pub fn ask_app<T>(f: impl FnOnce(&mut App) -> T) -> Option<T> {
    // Changing a window can report back while it is still being changed. Those reports only
    // repeat what is already known, so they are skipped.
    APP.with(|app| app.try_borrow_mut().ok()?.as_mut().map(f))
}

pub fn with_app(f: impl FnOnce(&mut App)) {
    ask_app(f);
}

/// Runs after the current window event, because windows can't be changed in the middle of one.
pub fn soon(f: impl FnOnce(&mut App) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || with_app(f));
}

pub fn later(after: Duration, f: impl FnOnce(&mut App) + 'static) {
    slint::Timer::single_shot(after, move || with_app(f));
}

impl App {
    /// Both windows carry a copy of the conversation, so it can move between them.
    pub fn talks(&self) -> [Talk<'_>; 2] {
        [Talk::get(&self.main), Talk::get(&self.chat)]
    }

    pub fn options(&self) -> [Options<'_>; 2] {
        [Options::get(&self.main), Options::get(&self.chat)]
    }

    /// The button opens the settings and closes them again.
    pub fn settings(&mut self) {
        self.show_page(match self.page {
            Page::Settings if self.place != Place::Closed => Page::Talk,
            _ => Page::Settings,
        });
    }

    // ---- core

    pub fn ask(&mut self, ask: impl Into<Option<Ask>>) {
        if let Some(ask) = ask.into()
            && !self.broken
        {
            self.core.audio.stop_if_needed(&ask);
            self.asks.push_back(ask);
            // Otherwise a later try is already on its way.
            if self.asks.len() == 1 {
                self.hand_over();
            }
        }
    }

    /// Core takes a limited number at a time.
    fn hand_over(&mut self) {
        while let Some(ask) = self.asks.front() {
            if self.core.send(ask.clone()).is_err() {
                later(BUSY, |app| {
                    // If core has ended, this finds out.
                    app.listen_to_core();
                    app.hand_over();
                });
                return;
            }
            self.asks.pop_front();
        }
    }

    /// Takes everything core has said since the last time.
    pub fn listen_to_core(&mut self) {
        loop {
            match self.core.try_recv() {
                Ok(tell) => {
                    self.keep_draft();
                    let change = self.talks.hear(tell);
                    self.show_change(&change);
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => return self.lose_core(),
            }
        }
    }

    /// Core has ended without being asked to.
    fn lose_core(&mut self) {
        if self.ending.is_some() {
            let _ = slint::quit_event_loop();
        }
        if self.broken || self.ending.is_some() {
            return;
        }
        (self.broken, self.leaving) = (true, false);
        self.asks.clear();
        self.talks.lose_core();
        self.show_me();
        self.show_talk();
        self.show_call();
        self.show_found();
        self.question(
            "Damson has to be restarted",
            "It stopped working. Saved messages are safe. Copy the text you haven't sent before \
             you quit.",
            "Quit",
        );
    }

    /// About the program itself, so its button ends it.
    fn question(&mut self, headline: &str, text: &str, action: &str) {
        self.say(Which::Main, headline, text, action);
        self.main.window().set_minimized(false);
    }

    /// Takes the place of a question about a friend that is still open.
    fn say(&mut self, window: Which, headline: &str, text: &str, action: &str) {
        if let Some((there, ..)) = self.asked.take() {
            self.question_in(there).set_open(false);
        }
        let question = self.question_in(window);
        question.set_headline(headline.into());
        question.set_text(text.into());
        question.set_action(action.into());
        question.set_open(true);
    }

    fn question_in(&self, window: Which) -> Question<'_> {
        match window {
            Which::Main => Question::get(&self.main),
            Which::Chat => Question::get(&self.chat),
        }
    }

    /// The button of the question in this window.
    pub fn confirm(&mut self, window: Which) {
        match self.asked.take_if(|(there, ..)| *there == window) {
            Some((_, chat, change)) => self.manage(chat, change),
            None if window == Which::Main => self.finish(),
            None => {}
        }
    }

    /// Core gets the drafts first.
    pub fn quit(&mut self) {
        if self.leaving || self.ending.is_some() {
            return;
        }
        self.keep_drafts();
        if self.talks.keeping() && !self.broken {
            self.leaving = true;
            later(PATIENCE, |app| {
                if app.leaving {
                    app.leave();
                }
            });
        } else {
            self.leave();
        }
    }

    /// Asks first if text would be lost.
    fn leave(&mut self) {
        self.leaving = false;
        let names = self.talks.unsaved().join(", ");
        if names.is_empty() {
            self.finish();
        } else {
            let text = format!("Your unsent text to {names} isn't saved and can be lost.");
            self.question("Quit Damson?", &text, "Quit");
        }
    }

    /// Ends the program once core has saved everything and disconnected.
    pub fn finish(&mut self) {
        if self.ending.is_some() {
            return;
        }
        self.ending = Some(Instant::now() + ENDING);
        if self.broken {
            let _ = slint::quit_event_loop();
            return;
        }
        self.keep_draft();
        let look = self.talks.last_look();
        self.ask(look);
        for ask in self.talks.keep_drafts(true) {
            self.ask(ask);
        }
        self.ask(Ask::Shutdown);
        self.main.set_closing(true);
        let _ = self.chat.hide();
        later(ENDING, |_| drop(slint::quit_event_loop()));
    }

    /// The system ends the program, for example with Quit in the menu or the Dock, or by logging out.
    /// No window event comes anymore, so this waits for core right here.
    pub fn end_now(&mut self) {
        self.core.audio.stop_if_needed(&Ask::Shutdown);
        if self.ending.is_none() {
            // Core takes these in order, so what comes last is saved before it closes.
            self.keep_draft();
            self.asks.extend(self.talks.last_look());
            self.asks.extend(self.talks.keep_drafts(true));
            self.asks.push_back(Ask::Shutdown);
        }
        let end = *self.ending.get_or_insert_with(|| Instant::now() + ENDING);
        while Instant::now() < end {
            while let Some(ask) = self.asks.front()
                && self.core.send(ask.clone()).is_ok()
            {
                self.asks.pop_front();
            }
            match self.core.try_recv() {
                Ok(Tell::Stopped) | Err(TryRecvError::Disconnected) => return,
                Ok(_) => {}
                Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    pub fn show_change(&mut self, change: &Change) {
        if change.stopped {
            // Unasked, it is as if core had ended by itself.
            return self.lose_core();
        }
        if change.look {
            let ask = self.talks.next_look();
            self.ask(ask);
            self.show_look();
        }
        if let Some(chat) = change.kept {
            let ask = self.talks.keep_next(chat);
            self.ask(ask);
            if self.leaving && !self.talks.keeping() {
                self.leave();
            }
        }
        if change.me {
            self.show_me();
        }
        if change.chats {
            let known = |id: &ChatId| self.talks.chat(*id).is_some();
            if self.current.filter(known).is_none() {
                self.current = self.talks.chats.first().map(|c| c.id);
                self.ask(self.current.map(Ask::Open));
                if self.page == Page::Search {
                    self.end_search();
                    self.page = Page::Talk;
                }
            }
            self.show_list();
            self.show_blocked();
        }
        if change.offers && !change.chats {
            self.show_list();
        }
        // Another chat must never open under the text that somebody is typing.
        let adding = matches!(self.page, Page::Add | Page::Request(_));
        if let Page::Request(id) = self.page
            && !self.talks.answering(id)
            && !self.talks.requests.iter().any(|r| r.id == id)
        {
            let unmade = self.talks.unmade.as_ref();
            let told = unmade.is_some_and(|(request, _)| request.id == id);
            // The page with the code says what became of it and who is still asking.
            self.page = if told || !self.talks.requests.is_empty() {
                Page::Add
            } else {
                Page::Talk
            };
        }
        if let Some(chat) = change.joined.filter(|_| adding) {
            self.open(chat);
        }
        if change.call {
            let ask = self.talks.calls.next();
            self.ask(ask);
            self.settle_call();
            if self.talks.calls.now.is_some_and(|c| c.stuck()) {
                self.question("Restart Damson", "An audio device may still be on. Quit Damson and open it again before the next call.", "");
            }
        }
        if change.call || change.chats {
            self.show_call();
        }
        self.show_talk();
        self.show_person();
        // They may have started or stopped typing.
        if change.chats || (change.talk.is_some() && change.talk == self.current) {
            self.show_lines(change.older);
            if change.sent {
                self.show_newest();
            }
        }
        if change.invite {
            self.show_invite();
        }
        if change.search {
            self.show_found();
        }
        if let Some(chat) = change.unmanaged {
            self.show_unmanaged(chat);
        }
        self.look();
    }

    // ---- my profile

    pub fn create_profile(&mut self, name: &str) {
        let ask = self.talks.me.create(name);
        self.ask(ask);
        self.show_me();
    }

    /// `id` is the number of a profile.
    pub fn open_profile(&mut self, id: &str) {
        let ask = id.parse().ok().map(ProfileId);
        let ask = ask.and_then(|id| self.talks.me.open(id));
        self.ask(ask);
        self.show_me();
    }

    fn show_me(&self) {
        let me = &self.talks.me;
        let start = Start::get(&self.main);
        start.set_open(me.opened.is_none());
        start.set_known(me.profiles.is_some());
        start.set_busy(me.busy);
        start.set_problem(match me.problem {
            _ if self.broken => "Damson has to be restarted.".into(),
            Some(problem) => view::profile_problem(problem).into(),
            None => "".into(),
        });
        let shown = |p: &Profile| ProfileItem {
            id: p.id.0.to_string().into(),
            name: p.name.as_str().into(),
            initial: view::initial(&p.name).into(),
        };
        let profiles = me.profiles.iter().flatten().map(shown);
        start.set_profiles(ModelRc::from(Rc::new(profiles.collect::<VecModel<_>>())));
        let name = self.my_name();
        for mine in [Mine::get(&self.main), Mine::get(&self.chat)] {
            mine.set_name(name.into());
            mine.set_initial(view::initial(name).into());
            mine.set_standing(view::connection(me.connection).into());
        }
    }

    fn my_name(&self) -> &str {
        self.talks.me.opened.as_ref().map_or("", |p| &p.name)
    }

    /// An entry of my menu.
    pub fn my_menu(&mut self, what: &str) {
        match what {
            "Online" => self.ask(Ask::GoOnline),
            "Offline" => self.ask(Ask::GoOffline),
            _ => self.open_another(),
        }
    }

    /// Each running Damson has one profile open, so another profile needs another one.
    fn open_another(&mut self) {
        let another = std::env::current_exe().and_then(|path| {
            std::process::Command::new(path)
                .stdin(std::process::Stdio::null())
                .spawn()
        });
        match another {
            // Waiting for its end lets the system forget it.
            Ok(mut another) => drop(std::thread::spawn(move || another.wait())),
            Err(_) => {
                let headline = "Damson can't be opened again";
                let text = "Your computer didn't allow it. Open Damson like you did this one.";
                self.question(headline, text, "");
            }
        }
    }

    // ---- chats and conversations

    pub fn focus(&mut self, which: Which, focused: bool) {
        if focused {
            self.focused = Some(which);
        } else if self.focused == Some(which) {
            self.focused = None;
            self.keep_drafts();
        }
        self.look();
    }

    /// Reports the conversation as seen if its end is on the screen in the focused window.
    pub fn look(&mut self) {
        let (which, talk) = match self.place {
            Place::Inside => (Which::Main, Talk::get(&self.main)),
            Place::Outside => (Which::Chat, Talk::get(&self.chat)),
            Place::Closed => return,
        };
        let on_screen = self.focused == Some(which) && talk.get_at_end();
        if let (true, Page::Talk, Some(chat)) = (on_screen, self.page, self.current) {
            if self.talks.see_offer(chat) {
                self.show_list();
            }
            let ask = self.talks.seen(chat);
            self.ask(ask);
        }
    }

    /// The message under the pointer, if there is one, opens its menu.
    pub fn right_click(&mut self, which: Which) {
        let [main, chat] = self.talks();
        let talk = if which == Which::Main { main } else { chat };
        talk.set_right_clicks(talk.get_right_clicks() + 1);
    }

    /// The text field is the newest version of the draft.
    pub fn keep_draft(&mut self) {
        let [main, chat] = self.talks();
        let here = if self.place == Place::Outside {
            chat
        } else {
            main
        };
        let draft = here.get_draft().into();
        // The other pages have no text field, and the last draft is already kept.
        if let (Page::Talk, Some(chat)) = (self.page, self.current) {
            self.talks.talk(chat).write(draft);
        }
    }

    /// The text field was edited. `selected` is the selection before that, in bytes.
    pub fn typed(&mut self, draft: &str, selected: (i32, i32), cursor: i32) {
        let Some(chat) = self.current else { return };
        let at = |place: i32| usize::try_from(place).unwrap_or(0);
        let (from, to) = (at(selected.0), at(selected.1));
        let selected = from.min(to)..from.max(to);
        self.talks
            .talk(chat)
            .edit(draft.into(), selected, at(cursor));
        if !self.keeping {
            self.keeping = true;
            later(KEEP, |app| {
                app.keeping = false;
                app.keep_drafts();
            });
        }
    }

    /// Core keeps what I haven't sent, so it is still there after a restart.
    fn keep_drafts(&mut self) {
        self.keep_draft();
        for ask in self.talks.keep_drafts(false) {
            self.ask(ask);
        }
    }

    pub fn open(&mut self, chat: ChatId) {
        self.end_search();
        self.current = Some(chat);
        self.page = Page::Talk;
        self.ask(Ask::Open(chat));
        self.show_list();
        self.show_talk();
        self.show_lines(false);
        self.show_newest();
    }

    /// `id` is a row of the list.
    pub fn pick(&mut self, id: &str) {
        self.keep_drafts();
        match item(id) {
            Some(Item::Request(request)) => self.show_page(Page::Request(request)),
            Some(Item::Chat(chat)) => {
                self.open(chat);
                self.bring_chat();
            }
            None => {}
        }
    }

    pub fn show_page(&mut self, page: Page) {
        self.keep_drafts();
        self.end_search();
        self.page = page;
        self.show_list();
        self.show_talk();
        self.show_invite();
        self.bring_chat();
    }

    pub fn bring_chat(&mut self) {
        match self.place {
            Place::Closed => soon(App::join),
            // Bring it to the front without taking the keyboard from the list.
            Place::Outside => {
                self.chat.window().with_winit_window(|w| {
                    w.set_window_level(WindowLevel::AlwaysOnTop);
                    w.set_window_level(WindowLevel::Normal);
                });
            }
            Place::Inside => {}
        }
    }

    /// Moves through the rows that are shown, not through those a search hides.
    pub fn step(&mut self, by: i32) {
        let shown = self.list.row_count() as i32;
        if shown > 0 {
            let next = match self.main.get_selected() {
                -1 => 0,
                now => (now + by).clamp(0, shown - 1),
            };
            if let Some(chat) = self.list.row_data(next as usize) {
                self.pick(&chat.id);
            }
        }
    }

    pub fn search(&mut self, find: &str) {
        self.find = find.into();
        self.main.set_searching(!find.trim().is_empty());
        self.show_list();
    }

    pub fn sort(&mut self, order: &str) {
        self.main.set_order(order.into());
        self.show_list();
    }

    pub fn show_list(&self) {
        let order = self.main.get_order();
        self.list
            .set_vec(view::list(&self.talks, &self.find, &order));
        self.show_selected();
    }

    pub fn show_selected(&self) {
        let selected = match (self.page, self.current) {
            (Page::Talk | Page::Search, Some(chat)) => Some(Item::Chat(chat)),
            (Page::Request(request), _) => Some(Item::Request(request)),
            _ => None,
        };
        let selected = selected.filter(|_| self.place != Place::Closed);
        let at = selected.and_then(|s| self.list.iter().position(|row| item(&row.id) == Some(s)));
        self.main.set_selected(at.map_or(-1, |at| at as i32));
    }

    /// What one can do with a friend from a menu or the card in this window.
    pub fn friend(&mut self, chat: ChatId, what: &str, window: Which) {
        match what {
            "Write" => {
                self.keep_draft();
                self.open(chat);
                self.bring_chat();
            }
            "Remove…" => self.ask_about(window, chat, Management::Remove),
            "Block…" => self.ask_about(window, chat, Management::Block),
            view::UNBLOCK => self.manage(chat, Management::Unblock),
            view::ADD_FRIEND => self.show_page(Page::Add),
            "Call" => self.call(chat),
            _ => self.ask(Ask::Reconnect(chat)),
        }
    }

    /// The button of the notice above the text field.
    pub fn help(&mut self, what: &str) {
        if what == view::GO_ONLINE {
            self.ask(Ask::GoOnline);
        } else if let Some(chat) = self.current {
            self.friend(chat, what, self.chat_window());
        }
    }

    /// The window that shows the conversation.
    pub fn chat_window(&self) -> Which {
        match self.place {
            Place::Outside => Which::Chat,
            Place::Inside | Place::Closed => Which::Main,
        }
    }

    /// Asks before a friendship ends.
    fn ask_about(&mut self, window: Which, id: ChatId, change: Management) {
        let question = self.talks.chat(id).and_then(|c| view::parting(&change, c));
        if let Some((headline, text, action)) = question {
            self.say(window, &headline, text, action);
            self.asked = Some((window, id, change));
        }
    }

    fn manage(&mut self, chat: ChatId, change: Management) {
        // The draft is safe before anything ends.
        self.keep_drafts();
        let ask = self.talks.manage(chat, change);
        self.ask(ask);
        self.show_talk();
        self.show_person();
    }

    /// The card says it if that is where I tried it.
    fn show_unmanaged(&mut self, id: ChatId) {
        let Some((change, why)) = self.talks.talk(id).unmanaged.clone() else {
            return;
        };
        let naming = |(chat, window)| {
            let person = self.person(window);
            chat == id && person.get_open() && person.get_naming()
        };
        let unnamed = matches!(change, Management::Rename(_)) && why != DurabilityUnknown;
        if unnamed && self.looking.is_some_and(naming) {
            return;
        }
        let Some(chat) = self.talks.chat(id) else {
            return;
        };
        let (headline, text) = view::unmanaged(&change, why, chat);
        self.say(self.focused.unwrap_or(Which::Main), &headline, &text, "");
    }

    fn show_blocked(&self) {
        let blocked = Rc::new(VecModel::from(view::blocked(&self.talks)));
        for options in self.options() {
            options.set_blocked(ModelRc::from(Rc::clone(&blocked)));
        }
    }

    pub fn show_talk(&mut self) {
        self.show_selected();
        let chat = self.current.and_then(|id| self.talks.chat(id)).cloned();
        let connection = self.talks.me.connection;
        let (mut page, mut name, mut state) = ("add", String::new(), "offline");
        let (mut doing, mut verified, mut typing) = (String::new(), false, false);
        let (mut draft, mut more, mut loading) = (String::new(), false, false);
        let (mut notice, mut ready) = (view::Notice::default(), false);
        let bond = chat.as_ref().map_or("friend", view::bond);
        let (mut parcel, mut parcel_ready) = (None, false);
        let (mut parcel_wrong, mut parcel_sending) = (false, false);
        if let Some(chat) = &chat {
            (page, name, state) = ("talk", chat.name.clone(), view::state(chat));
            (doing, verified, typing) = (view::doing(chat), chat.verified, chat.typing);
            let talk = self.talks.talk(chat.id);
            talk.draft().clone_into(&mut draft);
            (more, loading) = (talk.more, talk.loading);
            notice = view::notice(self.broken, connection, chat, talk);
            ready = view::ready(self.broken, connection, chat, talk);
            if let Some(file) = &talk.parcel {
                parcel_ready = view::reachable(self.broken, connection, chat, talk) && file.ready();
                (parcel_wrong, parcel_sending) = (file.wrong(), file.sending());
                parcel = Some(view::parcel(file));
            }
            // Everything else is more urgent.
            if notice.headline.is_empty() && !chat.verified && self.talks.has_namesake(chat) {
                notice = view::namesake(&chat.name);
            }
        }
        let can_call = self.current.is_some_and(|c| self.talks.can_call(c));
        let hint = if state == "offline" && parcel.is_some() {
            "Files need a connection. Remove the file to queue text.".to_owned()
        } else if state == "offline" && notice.action.is_empty() {
            format!("Your text will be sent when {name} is back.")
        } else {
            format!("Write to {name}")
        };
        match self.page {
            Page::Talk => {}
            // Only a chat leads there.
            Page::Search => page = "search",
            Page::Add => page = "add",
            Page::Settings => page = "settings",
            Page::Request(id) => {
                let asks = self.talks.requests.iter().find(|r| r.id == id);
                (page, state) = ("request", "asks");
                // It can be gone while my answer is on its way.
                if let Some(asks) = asks {
                    name.clone_from(&asks.name);
                } else {
                    name = Talk::get(&self.main).get_name().into();
                }
            }
        }
        // Without a chat, only the settings and a request lead somewhere else.
        let can_go_back = chat.is_some() || !matches!(self.page, Page::Talk | Page::Add);
        for talk in self.talks() {
            talk.set_page(page.into());
            talk.set_id(
                self.current
                    .map_or("".into(), |c| format!("c{}", c.0).into()),
            );
            talk.set_initial(view::initial(&name).into());
            talk.set_name(name.as_str().into());
            talk.set_state(state.into());
            talk.set_bond(bond.into());
            talk.set_doing(doing.as_str().into());
            talk.set_verified(verified);
            talk.set_typing(typing);
            talk.set_ready(ready);
            talk.set_can_call(can_call);
            talk.set_parcel(parcel.is_some());
            let (start, end, detail) = parcel.clone().unwrap_or_default();
            talk.set_parcel_file(start.into());
            talk.set_parcel_end(end.into());
            talk.set_parcel_detail(detail.into());
            talk.set_parcel_wrong(parcel_wrong);
            talk.set_parcel_sending(parcel_sending);
            talk.set_parcel_ready(parcel_ready);
            talk.set_hint(hint.as_str().into());
            talk.set_more(more);
            talk.set_loading(loading);
            talk.set_problem(notice.headline.into());
            talk.set_problem_note(notice.detail.as_str().into());
            talk.set_problem_action(notice.action.into());
            talk.set_compact(self.talks.look.now.compact);
            talk.set_joined(self.place == Place::Inside);
            talk.set_can_go_back(can_go_back);
            // Setting the same text again would move the cursor.
            if talk.get_draft() != draft.as_str() {
                talk.set_draft(draft.as_str().into());
            }
        }
    }

    pub fn show_newest(&mut self) {
        self.newest += 1;
        for talk in self.talks() {
            talk.set_newest(self.newest);
        }
    }

    /// Changes only the lines that differ, so the list keeps its place.
    pub fn show_lines(&mut self, older: bool) {
        let Some(chat) = self.current else { return };
        let friend = self.talks.chat(chat).map(|c| c.name.clone());
        let friend = friend.unwrap_or_default();
        let talk = self.talks.talk(chat);
        let mut new = view::lines(&talk.rows, clock::now(), &chrono::Local);
        new.extend(talk.offer.as_ref().map(view::offered));
        let compact = self.talks.look.now.compact;
        view::roll(&mut new, self.my_name(), &friend, compact);
        if self.listed != Some(chat) {
            self.listed = Some(chat);
            self.lines.set_vec(new);
            return;
        }
        let old = self.lines.row_count();
        let same = |o: usize, n: usize| self.lines.row_data(o).as_ref() == Some(&new[n]);
        let most = old.min(new.len());
        let front = (0..most).take_while(|&i| same(i, i)).count();
        let ends = |i: usize| same(old - 1 - i, new.len() - 1 - i);
        let back = (0..most - front).take_while(|&i| ends(i)).count();
        // Between the two, lines are matched from their end, because older ones come in above.
        let (gone, came) = (old - front - back, new.len() - front - back);
        let shared = gone.min(came);
        for i in 0..shared {
            let (o, n) = (front + gone - 1 - i, front + came - 1 - i);
            self.lines.set_row_data(o, new[n].clone());
        }
        for _ in shared..gone {
            self.lines.remove(front);
        }
        for line in new[front..front + came - shared].iter().rev() {
            self.lines.insert(front, line.clone());
        }
        if older && came > shared {
            self.grown += 1;
            for talk in self.talks() {
                talk.set_above((came - shared) as i32);
                talk.set_grown(self.grown);
            }
        }
    }

    pub fn older(&mut self) {
        if let Some(chat) = self.current {
            let ask = self.talks.older(chat);
            self.ask(ask);
            self.show_talk();
        }
    }

    pub fn submit(&mut self) {
        self.keep_draft();
        if let (Page::Talk, Some(chat)) = (self.page, self.current) {
            // The text comes first, because it can be about the file.
            let ask = self.talks.submit(chat);
            self.ask(ask);
            let ask = self.talks.submit_file(chat);
            self.ask(ask);
            self.show_talk();
        }
    }

    // ---- calls

    /// My yes to a call with this friend. Theirs is still missing.
    fn call(&mut self, chat: ChatId) {
        let ask = self.talks.call(chat);
        self.ask(ask);
        self.show_calling();
    }

    /// A button on the strip. `id` is the call that it was drawn for.
    pub fn call_button(&mut self, id: &str, what: &str) {
        let calls = &mut self.talks.calls;
        let Some(call) = calls.now.filter(|c| view::call_id(c.id) == id) else {
            return;
        };
        let ask = match what {
            "Answer" => calls.answer(call.id),
            "End" => calls.end(call.id),
            "Mute" => calls.mute(call.id),
            "Deafen" => calls.deafen(call.id),
            "Close" => {
                calls.close(call.id);
                None
            }
            "Call Again" if call.ready => return self.call(call.chat),
            "Show" => return self.friend(call.chat, "Write", Which::Main),
            _ => return,
        };
        if matches!(what, "Mute" | "Deafen")
            && let Some(current) = calls.live()
        {
            self.core.audio.hold(call.id, current.wanted());
        }
        self.ask(ask);
        self.show_calling();
    }

    /// The strip and every button that starts a call.
    fn show_calling(&mut self) {
        self.show_call();
        self.show_talk();
        self.show_person();
    }

    /// Buttons that appeared by themselves wait a moment, and a goodbye doesn't stay.
    fn settle_call(&self) {
        let Some(call) = self.talks.calls.now else {
            return;
        };
        let (id, stage) = (call.id, call.stage);
        if !call.ready {
            later(SETTLE, move |app| {
                app.talks.calls.arm(id, stage);
                app.show_call();
            });
        }
        if call.mic == Device::Stopping && !call.slow {
            later(LINGER, move |app| {
                app.talks.calls.linger(id);
                app.show_call();
            });
        }
        if stage == Stage::Over(CallEnd::Theirs) {
            later(GOODBYE, move |app| {
                app.talks.calls.close(id);
                app.show_call();
            });
        }
    }

    fn show_call(&self) {
        let before = self.main.get_call();
        let call = self.talks.calls.now.as_ref();
        let item = call.and_then(|call| {
            let chat = self.talks.chat(call.chat)?;
            Some(view::call(call, chat, self.talks.can_call(call.chat)))
        });
        let old = self.calls.row_data(0);
        if item == old {
            return;
        }
        let what = |c: &CallItem| (c.id.clone(), c.stage.clone());
        if item.as_ref().map(what) != old.as_ref().map(what) {
            // The button that it names may be gone.
            Tip::get(&self.main).set_text("".into());
        }
        match item {
            // Another call gets new buttons, so none of the old ones can reach it.
            Some(item) if old.is_some_and(|old| old.id == item.id) => {
                self.calls.set_row_data(0, item);
            }
            item => self.calls.set_vec(item.into_iter().collect::<Vec<_>>()),
        }
        self.make_room(self.main.get_call() - before);
    }

    // ---- files

    /// Puts a file above the writing box of this chat, wherever I am by now.
    pub fn attach(&mut self, chat: ChatId, path: PathBuf) {
        if self.broken || !self.talks.attach(chat, path.clone()) {
            return;
        }
        self.show_talk();
        // A disk can take a while to answer.
        let source = path.clone();
        let started = std::thread::Builder::new().spawn(move || {
            let size = runtime::measure(&source);
            soon(move |app| {
                app.talks.measured(chat, &source, size);
                app.show_talk();
            });
        });
        if started.is_err() {
            self.talks
                .measured(chat, &path, Err(crate::link::FileProblem::Read));
            self.show_talk();
        }
    }

    pub fn detach(&mut self) {
        if let Some(chat) = self.current {
            self.talks.detach(chat);
            self.show_talk();
        }
    }

    /// The chat that takes files dropped on this window.
    fn drop_target(&self, which: Which) -> Option<ChatId> {
        let here = self.place != Place::Closed && self.chat_window() == which;
        let chat = self.talks.chat(self.current?)?;
        let free = here && self.page == Page::Talk && chat.bond == Bond::Friend;
        free.then_some(chat.id)
    }

    /// One more file is held over this window, or none is anymore.
    pub fn hold(&mut self, which: Which, over: bool) {
        let before = self.held.filter(|(there, _)| *there == which);
        self.held = over.then(|| (which, before.map_or(1, |(_, count)| count + 1)));
        self.show_held();
    }

    fn show_held(&self) {
        let held = self
            .held
            .filter(|(which, _)| self.drop_target(*which).is_some());
        let text = match held {
            None => "",
            Some((_, 1)) => "Drop the file here",
            Some(_) => "One file at a time",
        };
        for talk in self.talks() {
            talk.set_dropping(text.into());
        }
    }

    /// The system reports every dropped file on its own, after all of them were held. This runs
    /// right away, because the next click can open another chat.
    pub fn drop_file(&mut self, which: Which, path: PathBuf) {
        let held = self.held.take();
        self.show_held();
        if held == Some((which, 1))
            && let Some(chat) = self.drop_target(which)
        {
            self.attach(chat, path);
        }
    }

    /// Asks for a file. It is for this chat, even if I open another one meanwhile.
    pub fn choose_file(&mut self, id: &str) {
        if let Some(Item::Chat(chat)) = item(id)
            && self.current == Some(chat)
            && self.page == Page::Talk
        {
            self.ask_system(false, move |app, path| app.attach(chat, path));
        }
    }

    fn ask_system(&mut self, folder: bool, then: impl FnOnce(&mut Self, PathBuf) + Send + 'static) {
        if self.choosing || self.broken || self.leaving || self.ending.is_some() {
            return;
        }
        let window = self.window(self.chat_window());
        self.choosing = choose::ask(window, folder, move |path| {
            soon(move |app| {
                app.choosing = false;
                if let Some(path) = path {
                    then(app, path);
                }
            });
        });
    }

    /// `id` belongs to the chat that the file was shown in, not to the one that is open now.
    pub fn file(&mut self, chat: &str, what: &str, id: &str) {
        let (Some(Item::Chat(chat)), Ok(id)) = (item(chat), id.parse()) else {
            return;
        };
        match what {
            "Save" => match runtime::downloads() {
                Some(folder) => self.answer_file(chat, OfferId(id), FileAnswer::Save(folder)),
                None => self.talks.no_folder(chat, OfferId(id)),
            },
            "Save In…" => self.ask_system(true, move |app, folder| {
                app.answer_file(chat, OfferId(id), FileAnswer::Save(folder));
            }),
            "Decline" => self.answer_file(chat, OfferId(id), FileAnswer::Decline),
            "Stop" => self.ask(Ask::StopFile {
                chat,
                row: RowId(id),
            }),
            _ => {}
        }
        self.show_lines(false);
    }

    /// Does nothing if this offer has ended or was answered already.
    fn answer_file(&mut self, chat: ChatId, offer: OfferId, answer: FileAnswer) {
        let ask = self.talks.answer_file(chat, offer, answer);
        self.ask(ask);
        self.show_lines(false);
    }

    // ---- looking for messages

    /// Takes what I type. Core looks for it once I pause.
    pub fn look_for(&mut self, text: &str) {
        self.typed += 1;
        self.write_search(text);
        let text = text.trim();
        if text.is_empty() || too_long(text) {
            return self.search_now(text);
        }
        let (typed, text) = (self.typed, text.to_owned());
        later(PAUSE, move |app| {
            if app.typed == typed {
                app.search_now(&text);
            }
        });
    }

    /// Both windows carry the text, so it can move between them like the conversation.
    fn write_search(&self, text: &str) {
        for lookup in [Lookup::get(&self.main), Lookup::get(&self.chat)] {
            if lookup.get_text() != text {
                lookup.set_text(text.into());
            }
        }
    }

    fn search_now(&mut self, text: &str) {
        if let Some(chat) = self.current.filter(|_| !self.broken) {
            let ask = self.talks.search(chat, text);
            self.ask(ask);
            self.show_found();
        }
    }

    /// The results are gone with the page, and core stops looking.
    fn end_search(&mut self) {
        self.typed += 1;
        let ask = self.talks.end_search();
        self.ask(ask);
        self.write_search("");
        self.show_found();
    }

    fn show_found(&self) {
        let search = &self.talks.search;
        let friend = search.chat.and_then(|id| self.talks.chat(id));
        let friend = friend.map_or("", |c| &c.name);
        let (me, now) = (self.my_name(), clock::now());
        let hits = view::hits(search, me, friend, now, &chrono::Local);
        let hits = ModelRc::from(Rc::new(VecModel::from(hits)));
        for lookup in [Lookup::get(&self.main), Lookup::get(&self.chat)] {
            lookup.set_hits(hits.clone());
            lookup.set_times(lookup.get_times() + 1);
            lookup.set_note(view::search_note(search).into());
            lookup.set_failed(matches!(search.state, Finding::Failed(_)));
        }
    }

    // ---- the card about a friend

    fn person(&self, window: Which) -> Person<'_> {
        match window {
            Which::Main => Person::get(&self.main),
            Which::Chat => Person::get(&self.chat),
        }
    }

    pub fn look_at(&mut self, id: &str, window: Which) {
        let Some(Item::Chat(chat)) = item(id) else {
            return;
        };
        self.looking = Some((chat, window));
        self.person(window).set_comparing(false);
        self.person(window).set_naming(false);
        self.talks.talk(chat).unmanaged = None;
        self.show_person();
        self.person(window).set_open(true);
    }

    pub fn compare(&mut self) {
        if let Some((chat, window)) = self.looking
            && let Some(ask) = self.talks.compare(chat)
        {
            self.ask(ask);
            self.person(window).set_comparing(true);
            self.show_person();
        }
    }

    /// An empty name brings back the one they gave themselves.
    pub fn rename(&mut self, name: &str) {
        if let Some((chat, window)) = self.looking {
            self.manage(chat, Management::Rename(name.into()));
            // It is already like that.
            if !self.talks.talk(chat).managing() {
                self.person(window).set_naming(false);
            }
        }
    }

    pub fn verify(&mut self, value: &str) {
        if let Some((chat, _)) = self.looking {
            let ask = self.talks.verify(chat, value);
            self.ask(ask);
            self.show_person();
        }
    }

    fn show_person(&mut self) {
        let Some((id, window)) = self.looking else {
            return;
        };
        let Some(chat) = self.talks.chat(id).cloned() else {
            return self.person(window).set_open(false);
        };
        let talk = self.talks.talk(id);
        let (value, compared) = (talk.value.clone(), talk.compared);
        let saving = talk.managing();
        let problem = match &talk.unmanaged {
            Some((Management::Rename(_), why)) if *why != DurabilityUnknown => {
                view::manage_problem(*why)
            }
            _ => "",
        };
        let person = self.person(window);
        let saved = person.get_saving() && !saving && problem.is_empty();
        if saved || chat.bond != Bond::Friend {
            person.set_naming(false);
        }
        if chat.bond != Bond::Friend {
            person.set_comparing(false);
        }
        person.set_saving(saving);
        person.set_problem(problem.into());
        person.set_given(chat.given.as_str().into());
        person.set_bond(view::bond(&chat).into());
        person.set_can_call(self.talks.can_call(id));
        // It was right, so the card shows "verified" instead.
        if person.get_waiting() && compared == Compared::Idle {
            person.set_comparing(false);
        }
        let playing = view::state(&chat) == "play";
        person.set_name(chat.name.as_str().into());
        person.set_initial(view::initial(&chat.name).into());
        person.set_state(view::state(&chat).into());
        person.set_standing(view::standing(&chat).into());
        person.set_message(chat.status.as_str().into());
        person.set_doing(
            if playing {
                view::doing(&chat)
            } else {
                "".into()
            }
            .into(),
        );
        person.set_verified(chat.verified);
        person.set_shown(view::grouped(&value).into());
        person.set_outcome(view::compared(compared, &chat.name).into());
        person.set_waiting(compared == Compared::Waiting);
    }

    // ---- adding friends

    pub fn invites(&self) -> [Invite<'_>; 2] {
        [Invite::get(&self.main), Invite::get(&self.chat)]
    }

    pub fn show_invite(&mut self) {
        let invitation = self.talks.invitation.as_ref();
        let expires = invitation.and_then(|i| view::expires(i.expires, clock::now()));
        let code = invitation.filter(|_| expires.is_some());
        let code = code.map_or("", |i| &i.code);
        let asked = match self.page {
            Page::Request(id) => self.talks.requests.iter().find(|r| r.id == id),
            _ => None,
        };
        let rival = asked.is_some_and(|r| self.talks.has_rival(r));
        let doubtful = asked.is_some_and(|r| match r.known {
            RequestMatch::New => rival,
            RequestMatch::SameName => true,
            RequestMatch::SameKey | RequestMatch::Returning => false,
        });
        let advice = asked.map(|r| view::advice(r.known, &r.name, rival));
        let asked = asked.map(|r| view::asked(r.at, &chrono::Local));
        let answering = matches!(self.page, Page::Request(id) if self.talks.answering(id));
        let (news, alarming) = match (&self.talks.unmade, self.talks.no_invitation) {
            (Some((request, how)), _) => {
                let alarming = *how == Answered::Uncertain;
                (view::unmade(&request.name, *how), alarming)
            }
            (None, Some(problem)) => (view::no_code(problem), true),
            _ => {
                let newest = self.talks.requests.last();
                let used = |name| format!("{name} used your code. Open their request to answer.");
                let news = newest.map(|r| used(&r.name)).unwrap_or_default();
                (news, false)
            }
        };
        let joining = self.talks.joining;
        for invite in self.invites() {
            invite.set_code(code.into());
            invite.set_shown(view::grouped(code).into());
            invite.set_expires(expires.as_deref().unwrap_or_default().into());
            invite.set_news(news.as_str().into());
            invite.set_alarming(alarming);
            invite.set_creating(self.talks.inviting);
            invite.set_asked(asked.as_deref().unwrap_or_default().into());
            invite.set_advice(advice.as_deref().unwrap_or_default().into());
            invite.set_doubtful(doubtful);
            invite.set_answering(answering);
            invite.set_waiting(joining.ticket().is_some());
            invite.set_stopping(matches!(joining, Joining::Stopping(_)));
            invite.set_failed(matches!(joining, Joining::Failed(_)));
            invite.set_progress(view::joining(joining).into());
        }
        if expires.is_some() && !self.counting {
            self.counting = true;
            later(Duration::from_secs(1), |app| {
                app.counting = false;
                app.show_invite();
            });
        }
    }

    pub fn invite(&mut self) {
        let ask = self.talks.invite();
        self.ask(ask);
        self.show_invite();
    }

    pub fn join_with(&mut self, code: &str) {
        let ask = self.talks.join(code);
        self.ask(ask);
        self.show_invite();
    }

    pub fn stop_joining(&mut self) {
        let ask = self.talks.stop_joining();
        self.ask(ask);
        self.show_invite();
    }

    pub fn answer(&mut self, accept: bool) {
        if let Page::Request(request) = self.page {
            let ask = self.talks.answer(request, accept);
            self.ask(ask);
            self.show_invite();
        }
    }

    // ---- settings

    /// `what` is a part of the look, "save" to try saving it again, or "part" for a page.
    pub fn choose(&mut self, what: &str, value: i32) {
        let mut look = self.talks.look.now;
        match what {
            "layout" if value == 2 => look.layout = Layout::Shelf,
            "layout" => look.layout = Layout::List,
            "zoom" => look.zoom = u16::try_from(value).unwrap_or(100),
            "compact" => look.compact = value == 1,
            "dark" => look.dark = value == 1,
            "save" => {}
            _ => {
                for options in self.options() {
                    options.set_part(value);
                }
                return;
            }
        }
        let ask = self.talks.choose_look(look.normalized());
        self.ask(ask);
        self.show_look();
    }

    /// Changes only what looks different, because a new layout or size moves the windows.
    fn show_look(&mut self) {
        let look = self.talks.look.now;
        for skin in [Skin::get(&self.main), Skin::get(&self.chat)] {
            skin.set_dark(look.dark);
        }
        let problem = self.talks.look.problem.map(view::not_saved);
        for options in self.options() {
            options.set_problem(problem.as_deref().unwrap_or_default().into());
        }
        let layout = if look.layout == Layout::Shelf { 2 } else { 1 };
        if self.main.get_layout() != layout {
            self.show_layout(layout);
        }
        let zoom = i32::from(look.zoom);
        if Options::get(&self.main).get_zoom() != zoom {
            for options in self.options() {
                options.set_zoom(zoom);
            }
            show_scale(self);
            // The size that I chose last time comes with my profile, after the window was placed.
            if self.talks.me.opened.is_none() {
                center(self);
            }
        }
        if Talk::get(&self.main).get_compact() != look.compact {
            self.show_talk();
            self.show_lines(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_leads_to_its_chat_or_request() {
        assert_eq!(item("c12"), Some(Item::Chat(ChatId(12))));
        assert_eq!(item("r3"), Some(Item::Request(RequestId(3))));
        for odd in ["", "c", "x1", "c-1", "é1", "r1a"] {
            assert_eq!(item(odd), None, "{odd}");
        }
    }
}
