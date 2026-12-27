//! Geometry for splitting, snapping and rejoining chat windows. Rectangles use
//! physical screen pixels. Scale the interaction thresholds for each display.

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn right(self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(self) -> i32 {
        self.y + self.h
    }

    pub fn moved_by(self, dx: i32, dy: i32) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
            ..self
        }
    }
}

/// Docking edge relative to the contact list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Right,
    Below,
}

/// Snap tolerance in logical pixels.
pub const REACH: f32 = 16.0;
/// Drag threshold in logical pixels before detaching the chat.
pub const PULL: f32 = 12.0;

/// Split the window while reserving `keep` physical pixels for the contact list.
pub fn split(joined: Rect, keep: i32, side: Side) -> (Rect, Rect) {
    let Rect { x, y, w, h } = joined;
    match side {
        Side::Right => {
            let keep = keep.clamp(1, (w - 1).max(1));
            let list = Rect { x, y, w: keep, h };
            let chat = Rect {
                x: x + keep,
                y,
                w: (w - keep).max(1),
                h,
            };
            (list, chat)
        }
        Side::Below => {
            let keep = keep.clamp(1, (h - 1).max(1));
            let list = Rect { x, y, w, h: keep };
            let chat = Rect {
                x,
                y: y + keep,
                w,
                h: (h - keep).max(1),
            };
            (list, chat)
        }
    }
}

/// Extend the list away from a chat below it. A negative height takes it back.
pub fn grow_up(list: Rect, more: i32) -> Rect {
    Rect {
        y: list.y - more,
        h: list.h + more,
        ..list
    }
}

/// Rejoin the windows without moving the contact list.
pub fn join(list: Rect, chat: Rect, side: Side) -> Rect {
    match side {
        Side::Right => Rect {
            w: list.w + chat.w,
            ..list
        },
        Side::Below => Rect {
            h: list.h + chat.h,
            ..list
        },
    }
}

/// Position the chat beside the list with a gap in physical pixels.
pub fn beside(list: Rect, chat: Rect, side: Side, gap: i32) -> Rect {
    let (x, y) = match side {
        Side::Right => (list.right() + gap, list.y),
        Side::Below => (list.x, list.bottom() + gap),
    };
    Rect { x, y, ..chat }
}

/// Clamp the window to the screen, keeping its title bar reachable even if oversized.
pub fn on_screen(window: Rect, screen: Rect) -> Rect {
    Rect {
        x: window.x.min(screen.right() - window.w).max(screen.x),
        y: window.y.min(screen.bottom() - window.h).max(screen.y),
        ..window
    }
}

/// Return the translation to the docking position. Allow more offset along
/// the shared edge than across it so slightly misaligned windows can snap.
pub fn snap(list: Rect, chat: Rect, side: Side, scale: f32) -> Option<(i32, i32)> {
    let reach = (REACH * scale) as i32;
    let (dx, dy) = match side {
        Side::Right => (list.right() - chat.x, list.y - chat.y),
        Side::Below => (list.x - chat.x, list.bottom() - chat.y),
    };
    let (across, along) = match side {
        Side::Right => (dx, dy),
        Side::Below => (dy, dx),
    };
    (across.abs() <= reach && along.abs() <= reach * 3).then_some((dx, dy))
}

pub fn pulled(dx: i32, dy: i32, scale: f32) -> bool {
    let pull = PULL * scale;
    (dx as f32).hypot(dy as f32) >= pull
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHOLE: Rect = Rect {
        x: 100,
        y: 80,
        w: 780,
        h: 600,
    };

    #[test]
    fn splitting_and_joining_gives_the_same_window_back() {
        for (side, keep) in [(Side::Right, 232), (Side::Below, 140)] {
            let (list, chat) = split(WHOLE, keep, side);
            assert_eq!(join(list, chat, side), WHOLE);
            assert_eq!(snap(list, chat, side, 1.0), Some((0, 0)));
        }
    }

    /// A detached list shows the current call, a combined window doesn't.
    #[test]
    fn a_list_that_grew_for_a_call_still_gives_the_same_window_back() {
        let (list, chat) = split(WHOLE, 140, Side::Below);
        let taller = grow_up(list, 48);
        assert_eq!((taller.h, taller.bottom()), (188, chat.y));
        assert_eq!(snap(taller, chat, Side::Below, 1.0), Some((0, 0)));
        assert_eq!(join(grow_up(taller, -48), chat, Side::Below), WHOLE);
    }

    #[test]
    fn a_chat_that_was_resized_keeps_its_own_size_along_the_joint() {
        let (list, chat) = split(WHOLE, 232, Side::Right);
        let chat = Rect {
            w: 400,
            h: 300,
            ..chat
        };
        let joined = join(list, chat, Side::Right);
        assert_eq!((joined.w, joined.h), (632, 600));
    }

    #[test]
    fn it_snaps_only_near_the_right_edge_and_at_a_similar_height() {
        let (list, chat) = split(WHOLE, 232, Side::Right);
        assert_eq!(
            snap(list, chat.moved_by(12, -30), Side::Right, 1.0),
            Some((-12, 30))
        );
        assert_eq!(snap(list, chat.moved_by(20, 0), Side::Right, 1.0), None);
        assert_eq!(snap(list, chat.moved_by(0, 60), Side::Right, 1.0), None);
        // At higher scale factors the same physical drag covers fewer logical pixels.
        assert!(snap(list, chat.moved_by(20, 0), Side::Right, 1.5).is_some());
    }

    #[test]
    fn a_shelf_snaps_at_its_lower_edge() {
        let (list, chat) = split(WHOLE, 140, Side::Below);
        assert_eq!(
            snap(list, chat.moved_by(-25, 9), Side::Below, 1.0),
            Some((25, -9))
        );
        assert_eq!(snap(list, chat.moved_by(0, 25), Side::Below, 1.0), None);
    }

    #[test]
    fn a_chat_that_moves_aside_does_not_cover_the_list_or_snap() {
        let (list, chat) = split(WHOLE, 232, Side::Right);
        let aside = beside(list, chat, Side::Right, 24);
        assert_eq!((aside.x, aside.y), (list.right() + 24, list.y));
        assert_eq!((aside.w, aside.h), (chat.w, chat.h));
        assert_eq!(snap(list, aside, Side::Right, 1.0), None);
        let below = beside(list, chat, Side::Below, 24);
        assert_eq!((below.x, below.y), (list.x, list.bottom() + 24));
    }

    #[test]
    fn a_window_that_grows_past_the_screen_moves_back_onto_it() {
        let screen = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        assert_eq!(on_screen(WHOLE, screen), WHOLE);
        assert_eq!(on_screen(WHOLE.moved_by(1500, 0), screen).right(), 1920);
        // Keep the title bar accessible even when the window exceeds the display.
        let huge = Rect { h: 2000, ..WHOLE };
        assert_eq!(on_screen(huge, screen).y, 0);
    }

    #[test]
    fn a_click_or_a_small_slip_does_not_pull_the_chat_out() {
        assert!(!pulled(0, 0, 1.0));
        assert!(!pulled(7, 7, 1.0));
        assert!(pulled(0, 13, 1.0));
        assert!(!pulled(0, 13, 1.5));
    }

    #[test]
    fn odd_sizes_never_give_an_empty_window() {
        for keep in [-5, 0, 780, 5000] {
            let (list, chat) = split(WHOLE, keep, Side::Right);
            assert!(list.w >= 1 && chat.w >= 1, "keep {keep}");
        }
    }
}
