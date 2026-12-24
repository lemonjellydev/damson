//! One window that splits in two and joins again. Plain numbers in screen pixels, no toolkit.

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

/// Where the chat sits, seen from the list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Right,
    Below,
}

/// How close the edges must come before the windows snap, at 100% scaling.
pub const REACH: f32 = 16.0;
/// How far the chat must be pulled before it comes loose, at 100% scaling.
pub const PULL: f32 = 12.0;

/// Cuts the joined window in two. The list keeps `keep` pixels.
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

/// The one window that takes the place of both. The list stays where it is.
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

/// The chat at its place beside the list, `gap` pixels away.
pub fn beside(list: Rect, chat: Rect, side: Side, gap: i32) -> Rect {
    let (x, y) = match side {
        Side::Right => (list.right() + gap, list.y),
        Side::Below => (list.x, list.bottom() + gap),
    };
    Rect { x, y, ..chat }
}

/// Moves a window just far enough to be on the screen. Its top left corner matters most.
pub fn on_screen(window: Rect, screen: Rect) -> Rect {
    Rect {
        x: window.x.min(screen.right() - window.w).max(screen.x),
        y: window.y.min(screen.bottom() - window.h).max(screen.y),
        ..window
    }
}

/// How far the chat is from its place beside the list, if that is close enough to snap.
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

/// True once the pointer has gone far enough to pull the chat out.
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
        // The same distance on a display with larger pixels counts as closer.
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
        // Too large for the screen: the title bar has to stay reachable.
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
