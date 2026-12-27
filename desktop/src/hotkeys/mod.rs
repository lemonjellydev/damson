//! Shortcuts registered with the operating system. They work while another
//! program has the focus. Damson receives only the registered combinations and
//! installs no keyboard hook, so it never sees any other input.

use crate::keys::{Action, Chord, GLOBAL};
use crate::link::CallId;

#[cfg(target_os = "macos")]
#[path = "mac.rs"]
mod system;
#[cfg(windows)]
#[path = "win32.rs"]
mod system;

/// Whether this system offers global shortcuts.
pub const SUPPORTED: bool = cfg!(any(target_os = "macos", windows));

/// Names one registration. An event can wait in a queue while its shortcut is
/// released or assigned again, so a number is not used twice in a row.
pub type Id = u16;

/// Windows reserves higher numbers for shared libraries.
const LAST: Id = 0xbfff;

/// Native registration. An event reports the number of its registration.
pub trait Backend {
    /// Returns false if the system or another program holds the combination.
    fn register(&mut self, id: Id, chord: &Chord) -> bool;
    fn release(&mut self, id: Id);
    /// Whether the key is physically held. False if the system can't tell.
    fn down(&self, id: Id) -> bool;
    fn modifier_down(&self, modifier: u8) -> bool;
}

/// Tracks the registrations of this process. A registered combination no
/// longer reaches other programs, so hold one only while it has an effect.
pub struct Hotkeys {
    system: Option<Box<dyn Backend>>,
    /// Every registration belongs to this call and ends with it.
    call: Option<CallId>,
    held: [Option<(Id, Chord)>; GLOBAL.len()],
    /// Combinations the system refused. Tried again for the next call or after
    /// they were not wanted.
    refused: [Option<Chord>; GLOBAL.len()],
    last: Id,
}

fn slot(action: Action) -> Option<usize> {
    GLOBAL.iter().position(|a| *a == action)
}

impl Hotkeys {
    pub fn new() -> Self {
        #[cfg(any(target_os = "macos", windows))]
        let system = Some(Box::new(system::System::new()) as Box<dyn Backend>);
        #[cfg(not(any(target_os = "macos", windows)))]
        let system = None;
        Self::with(system)
    }

    pub fn with(system: Option<Box<dyn Backend>>) -> Self {
        Self {
            system,
            call: None,
            held: Default::default(),
            refused: Default::default(),
            last: 0,
        }
    }

    fn next_id(&mut self) -> Id {
        self.last = self.last % LAST + 1;
        self.last
    }

    /// Hold exactly the wanted combinations, in the order of `GLOBAL`. Without
    /// a call, hold none.
    pub fn hold(&mut self, call: Option<CallId>, wanted: [Option<Chord>; GLOBAL.len()]) {
        let same = self.call == call;
        self.call = call;
        let wanted = wanted.map(|chord| chord.filter(|_| call.is_some()));
        // Release first, so that a combination can move between the actions.
        for (slot, wanted) in wanted.iter().enumerate() {
            if wanted.is_none() || !same {
                self.refused[slot] = None;
            }
            let old =
                self.held[slot].take_if(|(_, chord)| !same || Some(&*chord) != wanted.as_ref());
            if let (Some((id, _)), Some(system)) = (old, &mut self.system) {
                system.release(id);
            }
        }
        for (slot, wanted) in wanted.into_iter().enumerate() {
            let Some(chord) = wanted else {
                continue;
            };
            if self.held[slot].is_some() || self.refused[slot].as_ref() == Some(&chord) {
                continue;
            }
            let id = self.next_id();
            let Some(system) = &mut self.system else {
                return;
            };
            if system.register(id, &chord) {
                (self.held[slot], self.refused[slot]) = (Some((id, chord)), None);
            } else {
                self.refused[slot] = Some(chord);
            }
        }
    }

    /// Check that a combination is available right now, without keeping it.
    pub fn available(&mut self, action: Action, chord: &Chord) -> bool {
        let id = self.next_id();
        let (Some(slot), Some(system)) = (slot(action), &mut self.system) else {
            return false;
        };
        self.refused[slot] = None;
        if self.held.iter().flatten().any(|(_, held)| held == chord) {
            return true;
        }
        if let Some((old, _)) = self.held[slot].take() {
            system.release(old);
        }
        let available = system.register(id, chord);
        if available {
            system.release(id);
        }
        available
    }

    pub fn refused(&self, action: Action, chord: &Chord) -> bool {
        slot(action).is_some_and(|slot| self.refused[slot].as_ref() == Some(chord))
    }

    /// The action of an event, unless its registration has ended meanwhile.
    pub fn action(&self, id: Id) -> Option<Action> {
        let current = |held: &Option<(Id, Chord)>| held.as_ref().is_some_and(|(own, _)| *own == id);
        self.held.iter().position(current).map(|slot| GLOBAL[slot])
    }

    pub fn id(&self, action: Action) -> Option<Id> {
        self.held[slot(action)?].as_ref().map(|(id, _)| *id)
    }

    /// A native release event may be missing. Renew only while every key of
    /// the registered combination is still held.
    pub fn down(&self, action: Action) -> bool {
        use crate::keys::{ALT, PRIMARY, SECONDARY, SHIFT};
        let held = slot(action).and_then(|i| self.held[i].as_ref());
        let Some(((id, chord), system)) = held.zip(self.system.as_ref()) else {
            return false;
        };
        system.down(*id)
            && [PRIMARY, SHIFT, ALT, SECONDARY]
                .into_iter()
                .all(|bit| chord.modifiers & bit == 0 || system.modifier_down(bit))
    }
}

/// Only a confirmed press authorizes voice transmission.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Hold {
    #[default]
    Up,
    /// Still held, but not pressed for this call. The key was down before its
    /// registration, or the microphone was muted. Requires a release first.
    Stale,
    Down(CallId),
}

impl Hold {
    /// Follow the key after an event or a periodic check. `down` is its confirmed
    /// position, and `call` identifies the call allowed to transmit.
    pub fn next(self, press: bool, down: bool, call: Option<CallId>) -> Self {
        match (self, call) {
            _ if !down => Self::Up,
            (Self::Up, Some(call)) if press => Self::Down(call),
            (Self::Down(own), Some(call)) if own == call => self,
            _ => Self::Stale,
        }
    }
}

/// Pass a native event to the UI thread, which decides whether it still counts.
#[cfg(any(target_os = "macos", windows))]
fn report(id: Id, down: bool) {
    crate::app::soon(move |app| app.hotkey(id, down));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::PRIMARY;
    use crate::link::Ticket;
    use std::cell::RefCell;
    use std::rc::Rc;

    const CALL: Option<CallId> = Some(CallId::Theirs(1));
    const NEXT: Option<CallId> = Some(CallId::Mine(Ticket(1)));

    /// Stands in for the operating system and records each call.
    #[derive(Default)]
    struct Desk {
        log: Vec<String>,
        taken: Option<Chord>,
        down: Option<Id>,
        modifiers: u8,
    }

    struct Fake(Rc<RefCell<Desk>>);

    impl Backend for Fake {
        fn register(&mut self, id: Id, chord: &Chord) -> bool {
            let mut desk = self.0.borrow_mut();
            let free = desk.taken.as_ref() != Some(chord);
            let sign = if free { '+' } else { '!' };
            desk.log.push(format!("{sign}{id} {}", chord.key));
            free
        }
        fn release(&mut self, id: Id) {
            self.0.borrow_mut().log.push(format!("-{id}"));
        }
        fn down(&self, id: Id) -> bool {
            self.0.borrow().down == Some(id)
        }
        fn modifier_down(&self, bit: u8) -> bool {
            self.0.borrow().modifiers & bit != 0
        }
    }

    fn fake() -> (Hotkeys, Rc<RefCell<Desk>>) {
        let desk = Rc::<RefCell<Desk>>::default();
        let keys = Hotkeys::with(Some(Box::new(Fake(Rc::clone(&desk)))));
        (keys, desk)
    }

    fn key(name: &str) -> Option<Chord> {
        Some(Chord::new(0, name))
    }

    fn log(desk: &RefCell<Desk>) -> Vec<String> {
        std::mem::take(&mut desk.borrow_mut().log)
    }

    #[test]
    fn releasing_one_modifier_ends_a_press_even_if_the_main_key_stays_down() {
        use crate::keys::SHIFT;
        let (mut keys, desk) = fake();
        let chord = Chord::new(PRIMARY | SHIFT, "F8");
        keys.hold(CALL, [None, None, Some(chord)]);
        let id = keys.id(Action::PushToTalk).unwrap();
        desk.borrow_mut().down = Some(id);
        desk.borrow_mut().modifiers = PRIMARY | SHIFT;
        let down = || keys.down(Action::PushToTalk);
        let held = Hold::Up.next(true, down(), CALL);
        assert!(matches!(held, Hold::Down(_)));
        for remaining in [SHIFT, PRIMARY, 0] {
            desk.borrow_mut().modifiers = remaining;
            let released = held.next(false, down(), CALL);
            assert_eq!(released, Hold::Up);
            desk.borrow_mut().modifiers = PRIMARY | SHIFT;
            assert_eq!(released.next(false, down(), CALL), Hold::Stale);
        }
    }

    #[test]
    fn only_differences_reach_the_system() {
        let (mut keys, desk) = fake();
        keys.hold(None, [key("F8"), None, None]);
        assert!(log(&desk).is_empty(), "nothing without a call");
        keys.hold(CALL, [key("F8"), None, None]);
        keys.hold(CALL, [key("F8"), None, None]);
        assert_eq!(log(&desk), ["+1 F8"]);
        // Both combinations change places. Each is released before its next use.
        keys.hold(CALL, [key("F8"), key("F9"), None]);
        keys.hold(CALL, [key("F9"), key("F8"), None]);
        assert_eq!(log(&desk), ["+2 F9", "-1", "-2", "+3 F9", "+4 F8"]);
        keys.hold(None, [key("F9"), key("F8"), None]);
        keys.hold(None, [None, None, None]);
        assert_eq!(log(&desk), ["-3", "-4"]);
    }

    #[test]
    fn a_late_event_never_reaches_another_call_or_action() {
        let (mut keys, desk) = fake();
        assert!(keys.available(Action::GlobalMute, &Chord::new(0, "F8")));
        assert_eq!(log(&desk), ["+1 F8", "-1"]);
        keys.hold(CALL, [key("F8"), None, None]);
        assert_eq!(keys.action(1), None, "pressed during the check");
        assert_eq!(keys.action(2), Some(Action::GlobalMute));
        // The next call gets the same combination under a new number.
        keys.hold(NEXT, [key("F8"), None, None]);
        assert_eq!(log(&desk), ["+2 F8", "-2", "+3 F8"]);
        assert_eq!(keys.action(2), None);
        assert_eq!(keys.action(3), Some(Action::GlobalMute));
        keys.hold(NEXT, [None, key("F8"), None]);
        assert_eq!(keys.action(3), None);
        assert_eq!(keys.action(4), Some(Action::GlobalDeafen));
        keys.hold(None, [None, key("F8"), None]);
        assert_eq!(keys.action(4), None);
        // The numbers stay in the range for programs.
        keys.last = LAST;
        keys.hold(CALL, [key("F8"), None, None]);
        assert_eq!(keys.action(1), Some(Action::GlobalMute));
    }

    #[test]
    fn a_refused_combination_is_reported_and_not_tried_all_the_time() {
        let (mut keys, desk) = fake();
        desk.borrow_mut().taken = key("F8");
        let f8 = Chord::new(0, "F8");
        keys.hold(CALL, [key("F8"), None, None]);
        keys.hold(CALL, [key("F8"), None, None]);
        assert_eq!(log(&desk), ["!1 F8"]);
        assert!(keys.refused(Action::GlobalMute, &f8));
        assert!(!keys.refused(Action::GlobalDeafen, &f8));
        assert_eq!(keys.action(1), None);
        keys.hold(NEXT, [key("F8"), None, None]);
        assert_eq!(log(&desk), ["!2 F8"], "tried again for the next call");
        desk.borrow_mut().taken = None;
        keys.hold(NEXT, [None, None, None]);
        assert!(!keys.refused(Action::GlobalMute, &f8));
        keys.hold(NEXT, [key("F8"), None, None]);
        assert_eq!(log(&desk), ["+3 F8"]);
        assert!(!keys.refused(Action::GlobalMute, &f8));
    }

    #[test]
    fn checking_a_combination_does_not_keep_it() {
        let (mut keys, desk) = fake();
        let (f8, f9) = (Chord::new(0, "F8"), Chord::new(PRIMARY, "F9"));
        assert!(keys.available(Action::GlobalMute, &f8));
        assert_eq!(log(&desk), ["+1 F8", "-1"]);
        desk.borrow_mut().taken = Some(f9.clone());
        keys.hold(CALL, [key("F8"), None, None]);
        assert!(keys.available(Action::GlobalMute, &f8), "held already");
        assert_eq!(log(&desk), ["+2 F8"]);
        assert!(!keys.available(Action::GlobalMute, &f9));
        assert_eq!(log(&desk), ["-2", "!4 F9"]);
        // The previous combination returns with the next update.
        keys.hold(CALL, [key("F8"), None, None]);
        assert_eq!(log(&desk), ["+5 F8"]);
        assert!(!keys.available(Action::Mute, &f8), "not a global action");
    }

    #[test]
    fn only_a_fresh_confirmed_press_allows_transmission() {
        use Hold::{Down, Stale, Up};
        let own = CallId::Theirs(1);
        assert_eq!(Up.next(true, true, CALL), Down(own));
        assert_eq!(Up.next(true, false, CALL), Up, "not confirmed");
        assert_eq!(Down(own).next(false, true, CALL), Down(own), "still held");
        assert_eq!(Down(own).next(false, false, CALL), Up);
        // Mute, another call or a key held before must not count as a press.
        for start in [
            Down(own).next(false, true, None),
            Down(own).next(false, true, NEXT),
            Up.next(true, true, None),
            Up.next(false, true, CALL),
        ] {
            assert_eq!(start, Stale);
            assert_eq!(start.next(false, true, CALL), Stale);
            assert_eq!(start.next(true, true, CALL), Stale, "a repeated event");
            let released = start.next(false, false, CALL);
            assert_eq!(released.next(true, true, CALL), Down(own));
        }
    }

    #[test]
    fn the_position_of_a_key_comes_from_its_registration() {
        let (mut keys, desk) = fake();
        desk.borrow_mut().down = Some(1);
        assert!(!keys.down(Action::PushToTalk));
        keys.hold(CALL, [None, None, key("F8")]);
        assert!(keys.down(Action::PushToTalk) && !keys.down(Action::GlobalMute));
        keys.hold(None, [None, None, key("F8")]);
        assert!(!keys.down(Action::PushToTalk));
    }

    #[test]
    fn tests_never_register_a_real_shortcut() {
        let mut keys = Hotkeys::new();
        assert!(!keys.available(Action::GlobalMute, &Chord::new(0, "F8")));
    }
}
