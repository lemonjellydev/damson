//! Keyboard shortcuts: the available actions, their saved form and the rules
//! for assigning keys. Window events and registered system shortcuts both
//! resolve to an `Action` here.

use crate::link::{KeyEntry, PUSH_TO_TALK};
use slint::winit_030::winit::keyboard::{Key, ModifiersState, NamedKey};

/// Command on macOS and Ctrl elsewhere, so that a profile keeps its meaning.
pub const PRIMARY: u8 = 1;
pub const SHIFT: u8 = 2;
pub const ALT: u8 = 4;
/// Control on macOS and the Windows or Super key elsewhere.
pub const SECONDARY: u8 = 8;

const MAC: bool = cfg!(target_os = "macos");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    SearchChat,
    FindChat,
    AddFriend,
    Settings,
    PreviousChat,
    NextChat,
    Mute,
    Deafen,
    GlobalMute,
    GlobalDeafen,
    /// Assigning keys turns push to talk on, and removing them turns it off.
    PushToTalk,
}

/// Actions that work while Damson has the focus.
pub const LOCAL: [Action; 8] = [
    Action::SearchChat,
    Action::FindChat,
    Action::AddFriend,
    Action::Settings,
    Action::PreviousChat,
    Action::NextChat,
    Action::Mute,
    Action::Deafen,
];

/// Actions registered with the operating system. They start without a key,
/// because a registered key no longer reaches other programs.
pub const GLOBAL: [Action; 3] = [Action::GlobalMute, Action::GlobalDeafen, Action::PushToTalk];

impl Action {
    /// Identifies the action in saved profiles. Never reuse or renumber.
    pub const fn number(self) -> u16 {
        match self {
            Self::SearchChat => 1,
            Self::FindChat => 2,
            Self::AddFriend => 3,
            Self::Settings => 4,
            Self::PreviousChat => 5,
            Self::NextChat => 6,
            Self::Mute => 7,
            Self::Deafen => 8,
            Self::GlobalMute => 9,
            Self::GlobalDeafen => 10,
            Self::PushToTalk => PUSH_TO_TALK,
        }
    }

    pub fn from_number(number: u16) -> Option<Self> {
        let mut all = LOCAL.into_iter().chain(GLOBAL);
        all.find(|action| action.number() == number)
    }

    pub fn global(self) -> bool {
        GLOBAL.contains(&self)
    }

    /// The same function in the other scope. Both may share one combination.
    fn twin(self) -> Option<Self> {
        match self {
            Self::Mute => Some(Self::GlobalMute),
            Self::Deafen => Some(Self::GlobalDeafen),
            Self::GlobalMute => Some(Self::Mute),
            Self::GlobalDeafen => Some(Self::Deafen),
            _ => None,
        }
    }

    /// Holding the key moves through the list. Everything else runs once.
    pub fn repeats(self) -> bool {
        matches!(self, Self::PreviousChat | Self::NextChat)
    }

    fn default(self) -> Option<Chord> {
        let (modifiers, key) = match self {
            Self::SearchChat => (PRIMARY, "f"),
            Self::FindChat => (PRIMARY, "k"),
            Self::AddFriend => (PRIMARY, "n"),
            Self::Settings => (PRIMARY, ","),
            Self::PreviousChat => (ALT, "Up"),
            Self::NextChat => (ALT, "Down"),
            Self::Mute => (PRIMARY | SHIFT, "m"),
            Self::Deafen => (PRIMARY | SHIFT, "d"),
            Self::GlobalMute | Self::GlobalDeafen | Self::PushToTalk => return None,
        };
        Some(Chord::new(modifiers, key))
    }
}

/// One key together with the modifiers held.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Chord {
    pub modifiers: u8,
    /// A name from `NAMES`, `F1` to `F20`, or the lowercase character that the
    /// key types without modifiers.
    pub key: String,
}

const NAMES: [(&str, NamedKey, &str); 11] = [
    ("Up", NamedKey::ArrowUp, "Up"),
    ("Down", NamedKey::ArrowDown, "Down"),
    ("Left", NamedKey::ArrowLeft, "Left"),
    ("Right", NamedKey::ArrowRight, "Right"),
    ("Home", NamedKey::Home, "Home"),
    ("End", NamedKey::End, "End"),
    ("PageUp", NamedKey::PageUp, "Page Up"),
    ("PageDown", NamedKey::PageDown, "Page Down"),
    ("Insert", NamedKey::Insert, "Insert"),
    ("Delete", NamedKey::Delete, "Delete"),
    ("Space", NamedKey::Space, "Space"),
];

const FUNCTION_KEYS: [NamedKey; 20] = [
    NamedKey::F1,
    NamedKey::F2,
    NamedKey::F3,
    NamedKey::F4,
    NamedKey::F5,
    NamedKey::F6,
    NamedKey::F7,
    NamedKey::F8,
    NamedKey::F9,
    NamedKey::F10,
    NamedKey::F11,
    NamedKey::F12,
    NamedKey::F13,
    NamedKey::F14,
    NamedKey::F15,
    NamedKey::F16,
    NamedKey::F17,
    NamedKey::F18,
    NamedKey::F19,
    NamedKey::F20,
];

impl Chord {
    pub fn new(modifiers: u8, key: &str) -> Self {
        let key = key.to_owned();
        Self { modifiers, key }
    }

    /// The number of a function key.
    pub fn function_key(&self) -> Option<u8> {
        let number = self.key.strip_prefix('F')?.parse().ok()?;
        (self.key == format!("F{number}") && (1..=20).contains(&number)).then_some(number)
    }

    /// The character of a key that isn't named.
    pub fn character(&self) -> Option<char> {
        let mut characters = self.key.chars();
        characters.next().filter(|_| characters.next().is_none())
    }

    fn known(&self) -> bool {
        let lowercase = |c: char| !c.is_control() && !c.is_whitespace() && c.to_lowercase().eq([c]);
        self.modifiers & !(PRIMARY | SHIFT | ALT | SECONDARY) == 0
            && (self.function_key().is_some()
                || NAMES.iter().any(|(name, ..)| *name == self.key)
                || self.character().is_some_and(lowercase))
    }

    /// Whether pressing this would type or edit text instead of being free for
    /// a shortcut. Option selects further characters on macOS.
    fn edits(&self) -> bool {
        if self.function_key().is_some() {
            return false;
        }
        let types = self.character().is_some() || self.key == "Space";
        let free = PRIMARY | SECONDARY | if MAC && types { 0 } else { ALT };
        self.modifiers & free == 0
    }

    /// Combinations that belong to text editing, the window or the system.
    fn reserved(&self) -> bool {
        let editing = matches!(self.key.as_str(), "a" | "c" | "v" | "x" | "y" | "z");
        let window = matches!(self.key.as_str(), "h" | "m" | "q" | "w");
        match self.modifiers {
            PRIMARY => editing || (MAC && window),
            m if m == PRIMARY | SHIFT => self.key == "z",
            ALT => !MAC && matches!(self.key.as_str(), "F4" | "Space"),
            _ => false,
        }
    }

    pub fn label(&self) -> String {
        let names = if MAC {
            ["Cmd", "Ctrl", "Option", "Shift"]
        } else if cfg!(windows) {
            ["Ctrl", "Win", "Alt", "Shift"]
        } else {
            ["Ctrl", "Super", "Alt", "Shift"]
        };
        let mut label = String::new();
        for (bit, name) in [PRIMARY, SECONDARY, ALT, SHIFT].into_iter().zip(names) {
            if self.modifiers & bit != 0 {
                label.push_str(name);
                label.push('+');
            }
        }
        match NAMES.iter().find(|(name, ..)| *name == self.key) {
            Some((.., shown)) => label.push_str(shown),
            None => label.extend(self.key.chars().flat_map(char::to_uppercase)),
        }
        label
    }
}

/// What a key press means before looking at the assigned shortcuts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Press {
    Chord(Chord),
    Escape,
    /// Tab leaves the control that waits for a shortcut.
    Tab,
    /// Only a modifier so far.
    Modifier,
    /// A key that can't be part of a shortcut.
    Other,
}

/// Interpret a key by the character it types without modifiers. `typed` is the
/// result with modifiers. It reveals AltGr, which Windows reports as Ctrl+Alt.
pub fn press(plain: &Key, typed: &Key, held: ModifiersState, keypad: bool) -> Press {
    let (primary, secondary) = if MAC {
        (held.super_key(), held.control_key())
    } else {
        (held.control_key(), held.super_key())
    };
    let mut modifiers = 0;
    for (on, bit) in [
        (primary, PRIMARY),
        (held.shift_key(), SHIFT),
        (held.alt_key(), ALT),
        (secondary, SECONDARY),
    ] {
        modifiers |= if on { bit } else { 0 };
    }
    let key = match plain {
        Key::Named(NamedKey::Escape) => return Press::Escape,
        Key::Named(NamedKey::Tab) => return Press::Tab,
        Key::Named(
            NamedKey::Shift
            | NamedKey::Control
            | NamedKey::Alt
            | NamedKey::AltGraph
            | NamedKey::Super
            | NamedKey::CapsLock
            | NamedKey::Fn
            | NamedKey::NumLock,
        ) => return Press::Modifier,
        Key::Named(named) => {
            let function = FUNCTION_KEYS.iter().position(|key| key == named);
            let name = NAMES.iter().find(|(_, key, _)| key == named);
            match (function, name) {
                (Some(at), _) => format!("F{}", at + 1),
                (_, Some((name, ..))) => (*name).to_owned(),
                _ => return Press::Other,
            }
        }
        // Registering a key by its character can't tell the keypad apart.
        Key::Character(_) if keypad => return Press::Other,
        Key::Character(text) => {
            let alt_gr = !MAC && modifiers & (PRIMARY | ALT) == PRIMARY | ALT;
            if let Key::Character(typed) = typed
                && alt_gr
                && typed.to_lowercase() != text.to_lowercase()
            {
                return Press::Other;
            }
            text.to_lowercase()
        }
        _ => return Press::Other,
    };
    let chord = Chord { modifiers, key };
    if chord.known() {
        Press::Chord(chord)
    } else {
        Press::Other
    }
}

/// Why a combination can't be assigned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// It would type or edit text.
    Edits,
    Reserved,
    Unsupported,
    Used(Action),
    /// The operating system or another program holds it.
    Taken,
}

/// The assigned shortcuts in their saved form. Missing entries use the default.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Keys {
    /// Includes actions of newer versions, which must survive a save.
    entries: Vec<KeyEntry>,
}

impl Keys {
    pub fn from_saved(entries: Vec<KeyEntry>) -> Self {
        Self { entries }
    }

    pub fn entries(&self) -> &[KeyEntry] {
        &self.entries
    }

    /// The saved combination, even if this version or system can't use it.
    pub fn saved(&self, action: Action) -> Option<Chord> {
        let entry = self.entries.iter().find(|e| e.action == action.number())?;
        (!entry.key.is_empty()).then(|| Chord::new(entry.modifiers, &entry.key))
    }

    /// The person's own choice, `Some(None)` if the shortcut was removed.
    /// Entries that this version would refuse fall back to the default.
    fn chosen(&self, action: Action) -> Option<Option<Chord>> {
        let entry = self.entries.iter().find(|e| e.action == action.number())?;
        if entry.key.is_empty() {
            return Some(None);
        }
        let chord = Chord::new(entry.modifiers, &entry.key);
        let usable = chord.known() && allowed(action, &chord).is_ok();
        usable.then_some(Some(chord))
    }

    pub fn get(&self, action: Action) -> Option<Chord> {
        if let Some(choice) = self.chosen(action) {
            return choice;
        }
        // A default gives way to a choice made for another action.
        let default = action.default()?;
        let claimed = |other: Action| {
            other != action
                && Some(other) != action.twin()
                && self.chosen(other).flatten().as_ref() == Some(&default)
        };
        let mut others = LOCAL.into_iter().chain(GLOBAL);
        (!others.any(claimed)).then_some(default)
    }

    /// The action of a key pressed in a Damson window.
    pub fn find(&self, chord: &Chord) -> Option<Action> {
        let assigned = |action: &Action| self.get(*action).as_ref() == Some(chord);
        LOCAL.into_iter().find(assigned)
    }

    pub fn check(&self, action: Action, chord: &Chord) -> Result<(), Refusal> {
        allowed(action, chord)?;
        let other = LOCAL.into_iter().chain(GLOBAL).find(|other| {
            *other != action
                && Some(*other) != action.twin()
                && self.get(*other).as_ref() == Some(chord)
        });
        other.map_or(Ok(()), |other| Err(Refusal::Used(other)))
    }

    /// Assign a checked combination, or remove the shortcut with `None`.
    pub fn set(&mut self, action: Action, chord: Option<Chord>) {
        self.entries.retain(|entry| entry.action != action.number());
        if chord == action.default() {
            return;
        }
        let (modifiers, key) = chord.map(|c| (c.modifiers, c.key)).unwrap_or_default();
        self.entries.push(KeyEntry {
            action: action.number(),
            modifiers,
            key,
        });
    }

    /// Whether `reset` would change anything.
    pub fn changed(&self) -> bool {
        self.entries.iter().any(resettable)
    }

    pub fn reset(&mut self) {
        self.entries.retain(|entry| !resettable(entry));
    }
}

/// Resetting shortcuts must never enable hands-free transmission.
fn resettable(entry: &KeyEntry) -> bool {
    Action::from_number(entry.action).is_some_and(|action| action != Action::PushToTalk)
}

fn allowed(action: Action, chord: &Chord) -> Result<(), Refusal> {
    if chord.edits() {
        return Err(Refusal::Edits);
    }
    // Windows keeps F12 for debuggers and the Windows key for itself.
    let system = cfg!(windows) && (chord.key == "F12" || chord.modifiers & SECONDARY != 0);
    if chord.reserved() || (action.global() && system) {
        return Err(Refusal::Reserved);
    }
    Ok(())
}

/// The shortcut being edited in the settings.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Editor {
    #[default]
    Idle,
    /// The next key press becomes the shortcut. Keeps the last refusal visible.
    Waiting(Action, Option<Refusal>),
    /// The combination belongs to another action and can be moved here.
    Conflict(Action, Chord, Action),
    Refused(Action, Refusal),
}

impl Editor {
    pub fn waiting(&self) -> Option<Action> {
        match self {
            Self::Waiting(action, _) => Some(*action),
            _ => None,
        }
    }

    pub fn note(&self, action: Action) -> Option<Refusal> {
        match self {
            Self::Waiting(at, refusal) if *at == action => *refusal,
            Self::Conflict(at, _, other) if *at == action => Some(Refusal::Used(*other)),
            Self::Refused(at, refusal) if *at == action => Some(*refusal),
            _ => None,
        }
    }

    /// Handle a key while waiting. Returns the combination to assign.
    pub fn hear(&mut self, press: Press, keys: &Keys) -> Option<(Action, Chord)> {
        let action = self.waiting()?;
        let refusal = match press {
            Press::Modifier => return None,
            Press::Escape | Press::Tab => {
                *self = Self::Idle;
                return None;
            }
            Press::Other => Refusal::Unsupported,
            Press::Chord(chord) => match keys.check(action, &chord) {
                Ok(()) => {
                    *self = Self::Idle;
                    return Some((action, chord));
                }
                // Only explicit removal may disable push to talk.
                Err(Refusal::Used(other)) if other != Action::PushToTalk => {
                    *self = Self::Conflict(action, chord, other);
                    return None;
                }
                Err(refusal) => refusal,
            },
        };
        *self = Self::Waiting(action, Some(refusal));
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(action: u16, modifiers: u8, key: &str) -> KeyEntry {
        let key = key.to_owned();
        KeyEntry {
            action,
            modifiers,
            key,
        }
    }

    fn all() -> impl Iterator<Item = Action> {
        LOCAL.into_iter().chain(GLOBAL)
    }

    #[test]
    fn saved_action_numbers_never_change() {
        let numbers: Vec<_> = all().map(Action::number).collect();
        assert_eq!(numbers, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
        assert!(all().all(|a| Action::from_number(a.number()) == Some(a)));
        assert!(Action::from_number(0).is_none() && Action::from_number(12).is_none());
    }

    #[test]
    fn every_default_can_be_assigned_and_belongs_to_one_action() {
        let keys = Keys::default();
        for action in LOCAL {
            let chord = keys.get(action).unwrap();
            assert!(chord.known());
            assert_eq!(keys.check(action, &chord), Ok(()), "{action:?}");
            assert_eq!(keys.find(&chord), Some(action));
        }
        assert!(GLOBAL.into_iter().all(|a| keys.get(a).is_none()));
        assert!(!keys.changed());
    }

    #[test]
    fn a_shortcut_can_be_changed_removed_and_restored() {
        let mut keys = Keys::default();
        let own = Chord::new(PRIMARY, "j");
        keys.set(Action::FindChat, Some(own.clone()));
        assert_eq!(keys.find(&own), Some(Action::FindChat));
        assert_eq!(keys.find(&Chord::new(PRIMARY, "k")), None);
        assert_eq!(keys.entries(), [entry(2, PRIMARY, "j")]);
        keys.set(Action::FindChat, None);
        assert_eq!(keys.entries(), [entry(2, 0, "")]);
        assert!(keys.get(Action::FindChat).is_none() && keys.changed());
        keys.set(Action::FindChat, Action::FindChat.default());
        assert!(keys.entries().is_empty() && !keys.changed());
    }

    #[test]
    fn actions_of_a_newer_version_survive_every_change() {
        let newer = entry(500, SHIFT, "F13");
        let mut keys = Keys::from_saved(vec![newer.clone(), entry(7, 0, "F8")]);
        keys.set(Action::Settings, None);
        keys.reset();
        assert_eq!(keys.entries(), [newer]);
        assert!(!keys.changed());
    }

    #[test]
    fn push_to_talk_ends_only_when_its_keys_are_removed() {
        let mut keys = Keys::default();
        assert!(keys.saved(Action::PushToTalk).is_none());
        let f8 = Chord::new(0, "F8");
        keys.set(Action::PushToTalk, Some(f8.clone()));
        keys.set(Action::Mute, None);
        keys.reset();
        assert!(!keys.changed(), "nothing left to restore");
        assert_eq!(keys.saved(Action::PushToTalk), Some(f8.clone()));
        // Another action can't take the keys over.
        let mut editor = Editor::Waiting(Action::GlobalMute, None);
        assert!(editor.hear(Press::Chord(f8), &keys).is_none());
        let used = Some(Refusal::Used(Action::PushToTalk));
        assert_eq!(editor, Editor::Waiting(Action::GlobalMute, used));
        keys.set(Action::PushToTalk, None);
        assert!(keys.entries().is_empty());
        // Keys that don't work here must not turn it off either.
        let keys = Keys::from_saved(vec![entry(11, 0, "F24")]);
        assert_eq!(keys.get(Action::PushToTalk), None);
        assert_eq!(keys.saved(Action::PushToTalk), Some(Chord::new(0, "F24")));
    }

    #[test]
    fn unusable_saved_entries_fall_back_to_the_default() {
        for (modifiers, key) in [
            (0, "f"),
            (SHIFT, "f"),
            (PRIMARY, "c"),
            (PRIMARY, "F"),
            (PRIMARY, "ab"),
            (PRIMARY, "F21"),
            (PRIMARY, "F01"),
            (PRIMARY, "\u{7f}"),
            (16, "f"),
        ] {
            let keys = Keys::from_saved(vec![entry(1, modifiers, key)]);
            assert_eq!(keys.get(Action::SearchChat), Action::SearchChat.default());
        }
    }

    #[test]
    fn a_default_gives_way_to_a_saved_choice() {
        let keys = Keys::from_saved(vec![entry(7, PRIMARY, "k")]);
        let chord = Chord::new(PRIMARY, "k");
        assert_eq!(keys.find(&chord), Some(Action::Mute));
        assert!(keys.get(Action::FindChat).is_none());
    }

    #[test]
    fn typing_and_editing_keys_need_another_modifier() {
        let keys = Keys::default();
        for (modifiers, key) in [
            (0, "m"),
            (SHIFT, "m"),
            (0, "Space"),
            (0, "Up"),
            (SHIFT, "Home"),
        ] {
            for action in [Action::Mute, Action::GlobalMute] {
                let refused = keys.check(action, &Chord::new(modifiers, key));
                assert_eq!(refused, Err(Refusal::Edits), "{modifiers} {key}");
            }
        }
        let option = keys.check(Action::GlobalMute, &Chord::new(ALT, "l"));
        assert_eq!(option.is_err(), MAC, "Option types characters on macOS");
        assert_eq!(keys.check(Action::Mute, &Chord::new(ALT, "Left")), Ok(()));
        assert_eq!(keys.check(Action::GlobalMute, &Chord::new(0, "F8")), Ok(()));
        for key in ["a", "c", "v", "x", "y", "z"] {
            let refused = keys.check(Action::Mute, &Chord::new(PRIMARY, key));
            assert_eq!(refused, Err(Refusal::Reserved), "{key}");
        }
        let redo = Chord::new(PRIMARY | SHIFT, "z");
        assert_eq!(keys.check(Action::Mute, &redo), Err(Refusal::Reserved));
    }

    #[test]
    fn only_the_same_function_may_share_a_combination() {
        let mut keys = Keys::default();
        let own = keys.get(Action::Mute).unwrap();
        assert_eq!(keys.check(Action::GlobalMute, &own), Ok(()));
        let used = Err(Refusal::Used(Action::Mute));
        assert_eq!(keys.check(Action::GlobalDeafen, &own), used);
        assert_eq!(keys.check(Action::Settings, &own), used);
        // A registered key never reaches the window, so it conflicts there too.
        let global = Chord::new(0, "F8");
        keys.set(Action::GlobalMute, Some(global.clone()));
        assert_eq!(keys.check(Action::Mute, &global), Ok(()));
        let used = Err(Refusal::Used(Action::GlobalMute));
        assert_eq!(keys.check(Action::Settings, &global), used);
        assert_eq!(keys.find(&global), None);
    }

    fn typed(plain: &str, typed: &str, held: ModifiersState) -> Press {
        let key = |text: &str| Key::Character(text.into());
        press(&key(plain), &key(typed), held, false)
    }

    #[test]
    fn a_press_is_read_by_the_plain_key() {
        let main = if MAC {
            ModifiersState::SUPER
        } else {
            ModifiersState::CONTROL
        };
        let shift = ModifiersState::SHIFT;
        let chord = |modifiers, key| Press::Chord(Chord::new(modifiers, key));
        assert_eq!(typed("1", "!", main | shift), chord(PRIMARY | SHIFT, "1"));
        // Caps Lock changes the character, not the shortcut.
        assert_eq!(typed("F", "F", main), chord(PRIMARY, "f"));
        let named = |key| {
            press(
                &Key::Named(key),
                &Key::Named(key),
                ModifiersState::ALT,
                false,
            )
        };
        assert_eq!(named(NamedKey::ArrowUp), chord(ALT, "Up"));
        assert_eq!(named(NamedKey::F20), chord(ALT, "F20"));
        assert_eq!(named(NamedKey::Shift), Press::Modifier);
        assert_eq!(named(NamedKey::Tab), Press::Tab);
        assert_eq!(named(NamedKey::Escape), Press::Escape);
        for key in [NamedKey::F21, NamedKey::Enter, NamedKey::AudioVolumeUp] {
            assert_eq!(named(key), Press::Other);
        }
        let one = Key::Character("1".into());
        assert_eq!(press(&one, &one, main, true), Press::Other, "keypad");
        // AltGr+Q types @ on a German keyboard and arrives as Ctrl+Alt.
        let both = ModifiersState::CONTROL | ModifiersState::ALT;
        assert_eq!(typed("q", "@", both) == Press::Other, !MAC);
        assert_ne!(typed("q", "q", both), Press::Other);
    }

    #[test]
    fn the_editor_waits_until_a_usable_key_is_pressed() {
        let keys = Keys::default();
        let mut editor = Editor::Waiting(Action::GlobalMute, None);
        let chord = |modifiers, key| Press::Chord(Chord::new(modifiers, key));
        assert_eq!(editor.hear(Press::Modifier, &keys), None);
        assert_eq!(editor, Editor::Waiting(Action::GlobalMute, None));
        for (press, why) in [
            (chord(0, "m"), Refusal::Edits),
            (chord(PRIMARY, "c"), Refusal::Reserved),
            (Press::Other, Refusal::Unsupported),
        ] {
            assert_eq!(editor.hear(press, &keys), None);
            assert_eq!(editor, Editor::Waiting(Action::GlobalMute, Some(why)));
            assert_eq!(editor.note(Action::GlobalMute), Some(why));
        }
        let free = Chord::new(0, "F8");
        let assigned = editor.hear(Press::Chord(free.clone()), &keys);
        assert_eq!(assigned, Some((Action::GlobalMute, free)));
        assert_eq!(editor, Editor::Idle);
        assert_eq!(editor.hear(chord(0, "F9"), &keys), None, "not waiting");
    }

    #[test]
    fn a_conflict_is_kept_for_a_move_and_escape_changes_nothing() {
        let keys = Keys::default();
        let taken = Chord::new(PRIMARY, "k");
        let mut editor = Editor::Waiting(Action::Mute, None);
        assert_eq!(editor.hear(Press::Chord(taken.clone()), &keys), None);
        let conflict = Editor::Conflict(Action::Mute, taken, Action::FindChat);
        assert_eq!(editor, conflict);
        assert_eq!(
            editor.note(Action::Mute),
            Some(Refusal::Used(Action::FindChat))
        );
        assert_eq!(editor.note(Action::FindChat), None);
        for leave in [Press::Escape, Press::Tab] {
            let mut editor = Editor::Waiting(Action::Mute, Some(Refusal::Edits));
            assert_eq!(editor.hear(leave, &keys), None);
            assert_eq!(editor, Editor::Idle);
        }
    }

    #[test]
    fn labels_name_the_keys_of_this_system() {
        let label = |modifiers, key| Chord::new(modifiers, key).label();
        let all = PRIMARY | SHIFT | ALT | SECONDARY;
        let expected = if MAC {
            "Cmd+Ctrl+Option+Shift+Page Up"
        } else if cfg!(windows) {
            "Ctrl+Win+Alt+Shift+Page Up"
        } else {
            "Ctrl+Super+Alt+Shift+Page Up"
        };
        assert_eq!(label(all, "PageUp"), expected);
        assert_eq!(label(0, "F8"), "F8");
        assert!(label(PRIMARY, "ä").ends_with("+Ä"));
    }
}
