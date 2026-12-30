//! The smileys: how they are typed, which a message shows, and their pictures.

use crate::art;
use crate::link::{SMILEYS, Smileys};
use slint::Image;
use std::cell::RefCell;
use std::collections::HashMap;

struct Smiley {
    name: &'static str,
    /// Ways to type it. The panel writes the first one.
    codes: &'static [&'static str],
    picture: &'static [u8],
}

macro_rules! smiley {
    ($name:literal, $file:literal, $($code:literal)+) => {
        Smiley {
            name: $name,
            codes: &[$($code),+],
            picture: include_bytes!(concat!("../art/smileys/", $file, ".png")),
        }
    };
}

/// The position is the number that friends exchange, so it never changes.
const ALL: [Smiley; SMILEYS as usize] = [
    smiley!("Smile", "smile", ":)" ":-)"),
    smiley!("Grin", "grin", ":D" ":-D"),
    smiley!("Wink", "wink", ";)" ";-)"),
    smiley!("Cool", "cool", "8)" "8-)"),
    smiley!("Tongue", "tongue", ":P" ":p" ":-P" ":-p"),
    smiley!("Laugh", "laugh", "xD" "XD"),
    smiley!("Sad", "sad", ":(" ":-("),
    smiley!("Cry", "cry", ":'(" ":'-("),
    smiley!("Wow", "wow", ":O" ":o" ":-O" ":-o"),
    smiley!("Angry", "angry", ">:(" ">:-("),
    smiley!("Love", "love", ":x" ":X" ":-x" ":-X"),
    smiley!("Heart", "heart", "<3"),
];

/// A message of up to this many smileys and nothing else shows them large.
const MOST: usize = 3;

pub fn names() -> impl Iterator<Item = &'static str> {
    ALL.iter().map(|smiley| smiley.name)
}

fn get(number: i32) -> Option<&'static Smiley> {
    ALL.get(usize::try_from(number).ok()?)
}

/// The smileys that a message consists of, or none if it says anything else.
/// A picture can't stand in a line of text, so there they stay as typed.
pub fn alone(text: &str) -> Vec<i32> {
    let mut words = text.split_whitespace();
    let mut found = Vec::new();
    for word in words.by_ref().take(MOST) {
        let number = ALL.iter().position(|smiley| smiley.codes.contains(&word));
        let Some(number) = number else {
            return Vec::new();
        };
        found.push(number as i32);
    }
    if words.next().is_some() {
        found.clear();
    }
    found
}

/// Smileys under a message, in their usual order, with who chose them.
pub fn under(mine: i32, theirs: i32) -> impl Iterator<Item = (i32, bool, bool)> {
    let chosen = |set: i32, number: u32| Smileys(u64::from(set.cast_unsigned())).has(number);
    (0..SMILEYS)
        .map(move |n| (n as i32, chosen(mine, n), chosen(theirs, n)))
        .filter(|(_, mine, theirs)| *mine || *theirs)
}

/// Put a smiley in place of the selected bytes. Returns the new text and caret.
/// Without a space around it, it could be read as part of a word.
pub fn insert(draft: &str, from: usize, to: usize, number: i32) -> Option<(String, usize)> {
    let (before, after) = (draft.get(..from)?, draft.get(to.max(from)..)?);
    let mut text = before.to_owned();
    if before
        .chars()
        .next_back()
        .is_some_and(|c| !c.is_whitespace())
    {
        text.push(' ');
    }
    text.push_str(get(number)?.codes[0]);
    if after.chars().next().is_some_and(|c| !c.is_whitespace()) {
        text.push(' ');
    }
    let caret = text.len();
    text.push_str(after);
    Some((text, caret))
}

/// Picture at this many physical pixels. Rows ask for the same few sizes again
/// and again while they scroll.
pub fn picture(number: i32, size: u32) -> Image {
    const KEPT: usize = 64;
    thread_local! {
        static DRAWN: RefCell<HashMap<(i32, u32), Image>> = RefCell::default();
    }
    let Some(smiley) = get(number) else {
        return Image::default();
    };
    DRAWN.with_borrow_mut(|drawn| {
        // Only a change of the scale or zoom adds sizes.
        if drawn.len() >= KEPT {
            drawn.clear();
        }
        let image = drawn.entry((number, size));
        image
            .or_insert_with(|| art::smiley(smiley.picture, size))
            .clone()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_smiley_has_its_own_codes_and_a_picture() {
        let mut codes: Vec<_> = ALL.iter().flat_map(|smiley| smiley.codes).collect();
        let all = codes.len();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), all);
        for (number, smiley) in ALL.iter().enumerate() {
            for code in smiley.codes {
                assert_eq!(alone(code), [number as i32], "{code}");
            }
            for size in [16, 28, 40, 80] {
                let drawn = picture(number as i32, size).size();
                assert_eq!((drawn.width, drawn.height), (size, size));
            }
        }
        assert_eq!(picture(12, 16).size().width, 0);
        assert_eq!(picture(-1, 16).size().width, 0);
    }

    /// Stored and exchanged messages contain these numbers.
    #[test]
    fn a_smiley_keeps_its_number() {
        let codes = ":) :D ;) 8) :P xD :( :'( :O >:( :x <3";
        let numbers: Vec<_> = codes.split(' ').flat_map(alone).collect();
        assert_eq!(numbers, Vec::from_iter(0..12));
    }

    #[test]
    fn only_a_message_of_smileys_shows_them_large() {
        assert_eq!(alone(" :)\n<3 "), [0, 11]);
        assert_eq!(alone(":) :) :)"), [0, 0, 0]);
        for text in [
            "",
            "  ",
            "Hi :)",
            ":) Hi",
            ":):)",
            ":) :) :) :)",
            "a :) :) :)",
        ] {
            assert!(alone(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn chosen_smileys_keep_their_order_and_ignore_unknown_ones() {
        let shown: Vec<_> = under(0b1001, 0b1010).collect();
        let (a, b, c) = ((0, true, false), (1, false, true), (3, true, true));
        assert_eq!(shown, [a, b, c]);
        assert_eq!(under(1 << 12, i32::MIN).count(), 0);
        assert_eq!(under(-1, 0).count(), 12);
    }

    #[test]
    fn a_smiley_goes_to_the_caret_and_keeps_apart_from_words() {
        for (draft, from, to, wanted, caret) in [
            ("", 0, 0, ":)", 2),
            ("Hi", 2, 2, "Hi :)", 5),
            ("Hi ", 3, 3, "Hi :)", 5),
            ("Hi you", 3, 3, "Hi :) you", 6),
            ("Hi you", 3, 6, "Hi :)", 5),
            ("né", 3, 3, "né :)", 6),
        ] {
            let done = insert(draft, from, to, 0);
            assert_eq!(done, Some((wanted.into(), caret)), "{draft}");
        }
        // Offsets inside a character or beyond the end change nothing.
        assert!(insert("né", 2, 2, 0).is_none());
        assert!(insert("Hi", 3, 3, 0).is_none());
        assert!(insert("Hi", 2, 2, 12).is_none());
    }
}
