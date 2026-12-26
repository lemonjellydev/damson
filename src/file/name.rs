//! Validates the single file name carried by a transfer offer. Both endpoints
//! reject ambiguous names before display or storage. The receiver chooses the
//! directory and resolves any local name collisions.

/// Portable file name subject to additional restrictions on the destination filesystem.
///
/// Avoid logging this value, even in errors.
#[derive(Clone, PartialEq, Eq)]
pub struct FileName(String);

#[derive(Debug, PartialEq, Eq)]
pub struct Unsuitable;

/// Limit the final name to 255 UTF-8 bytes. For valid Unicode this also
/// bounds the number of UTF-16 code units used on Windows.
const LONGEST: usize = 255;
const LAST_COPY: u16 = 999;
const LAST_NUMBER: &str = " (999)";
/// Keep the final characters visible even when the name is shortened.
const SHOWN_ENDING: usize = 20;

impl FileName {
    /// Reserve space for the longest collision suffix before accepting a name.
    pub const MAX_BYTES: usize = LONGEST - LAST_NUMBER.len();

    /// Validate both outgoing and incoming names before offering a transfer.
    /// Schema 5 also uses this grammar. Preserve a reader for existing names
    /// before tightening any rules for new transfers.
    pub fn new(name: &str) -> Result<Self, Unsuitable> {
        if name.len() > Self::MAX_BYTES {
            return Err(Unsuitable);
        }
        let (start, ending) = split(name);
        let suitable = start.chars().any(|c| !c.is_whitespace() && !invisible(c))
            // Files that start with a dot are hidden on macOS and Linux.
            && !name.starts_with(|c: char| c == '.' || c.is_whitespace())
            // Windows removes dots and spaces from the end.
            && !name.ends_with(|c: char| c == '.' || c.is_whitespace())
            && !name.chars().any(forbidden)
            // Invisible characters in the suffix can disguise the apparent extension.
            && !ending.chars().any(invisible)
            && !reserved(name);
        suitable.then(|| Self(name.to_owned())).ok_or(Unsuitable)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Return a truncatable prefix and the visible tail of the extension.
    /// Render these in separate text runs so bidirectional layout cannot
    /// move characters from the prefix into the displayed suffix.
    pub fn shown(&self) -> (&str, &str) {
        let (_, ending) = split(&self.0);
        let hidden = ending.chars().count().saturating_sub(SHOWN_ENDING);
        let bytes: usize = ending.chars().skip(hidden).map(char::len_utf8).sum();
        self.0.split_at(self.0.len() - bytes)
    }

    /// Try the original name first, then insert a number before the last
    /// extension. Callers must reserve each candidate without overwriting existing files.
    pub fn candidates(&self) -> impl Iterator<Item = String> + '_ {
        let (start, ending) = split(&self.0);
        let copies = (2..=LAST_COPY).map(move |n| format!("{start} ({n}){ending}"));
        std::iter::once(self.0.clone()).chain(copies)
    }
}

/// Split at the final dot, retaining the dot in the suffix.
fn split(name: &str) -> (&str, &str) {
    name.split_at(name.rfind('.').unwrap_or(name.len()))
}

fn forbidden(c: char) -> bool {
    c.is_control()
        // Reject path components, drive letters, alternate streams and reserved filename characters.
        || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        // Reject explicit line separators and bidirectional controls.
        || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        // Unicode noncharacters are reserved for internal use.
        || matches!(c, '\u{fdd0}'..='\u{fdef}')
        || u32::from(c) & 0xfffe == 0xfffe
}

/// Some format characters are valid in a name stem, including Persian text and emoji sequences.
fn invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{34f}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}'
        | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200d}' | '\u{2060}'..='\u{206f}'
        | '\u{2800}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}'
        | '\u{fff0}'..='\u{fffb}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
        | '\u{e0000}'..='\u{e0fff}')
}

/// Windows reserves device names even with an extension. Explorer also
/// interprets `desktop.ini` as folder configuration.
fn reserved(name: &str) -> bool {
    let device = name.split('.').next().unwrap_or(name);
    let device = device.trim_end_matches(' ').to_ascii_uppercase();
    let port = device
        .strip_prefix("COM")
        .or_else(|| device.strip_prefix("LPT"));
    let numbers = ['\u{b9}', '\u{b2}', '\u{b3}'];
    matches!(
        device.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || port.is_some_and(|n| {
        n.chars().count() == 1
            && n.chars()
                .all(|c| c.is_ascii_digit() || numbers.contains(&c))
    }) || name.eq_ignore_ascii_case("desktop.ini")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::Path;

    fn name(text: &str) -> FileName {
        FileName::new(text).unwrap_or_else(|_| panic!("{text:?} was refused"))
    }

    fn refused(text: &str) {
        assert!(FileName::new(text).is_err(), "{text:?} was accepted");
    }

    #[test]
    fn ordinary_names_stay_unchanged() {
        for text in [
            "a",
            "README",
            "photo.jpg",
            "archive.tar.gz",
            "photo (2).jpg",
            "a..b",
            "v1.2 notes",
            "100% sure & 'done' #1 ~$x [final], {ok}; a=b+c!.xlsx",
            "Screenshot 2004-01-02 at 8.50.11\u{202f}PM.png",
            "\u{dc}bung.txt",
            "U\u{308}bung.txt",
            "\u{441}\u{435}\u{43c}\u{44c}\u{44f}.jpg",
            "\u{5e9}\u{5dc}\u{5d5}\u{5dd}.pdf",
            "\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}.txt",
            "\u{2764}\u{fe0f}.png",
            "console.txt",
            "COM10.txt",
            "COM.txt",
            "nul2.txt",
            "auxiliary.c",
            "my con.txt",
            "desktop (2).ini",
        ] {
            assert_eq!(name(text).as_str(), text);
        }
    }

    #[test]
    fn paths_and_streams_are_refused() {
        for text in [
            "",
            ".",
            "..",
            "/",
            "\\",
            "/etc/hosts",
            "../photo.jpg",
            "..\\photo.jpg",
            "folder/photo.jpg",
            "folder\\photo.jpg",
            "photo.jpg/",
            "C:photo.jpg",
            "C:\\photo.jpg",
            "\\\\server\\share\\photo.jpg",
            "\\\\?\\C:\\photo.jpg",
            "photo.jpg:hidden",
            "photo.jpg::$DATA",
        ] {
            refused(text);
        }
    }

    #[test]
    fn characters_windows_does_not_allow_are_refused() {
        for c in ['<', '>', ':', '"', '/', '\\', '|', '?', '*'] {
            refused(&format!("a{c}b.txt"));
            refused(&format!("a.t{c}xt"));
        }
    }

    #[test]
    fn control_and_direction_characters_are_refused_anywhere() {
        let control = ('\0'..='\u{1f}').chain('\u{7f}'..='\u{9f}');
        let direction = ['\u{61c}', '\u{200e}', '\u{200f}', '\u{2028}', '\u{2029}']
            .into_iter()
            .chain('\u{202a}'..='\u{202e}')
            .chain('\u{2066}'..='\u{2069}');
        let never = ['\u{fdd0}', '\u{fdef}', '\u{fffe}', '\u{ffff}', '\u{10ffff}'];
        for c in control.chain(direction).chain(never) {
            for text in [
                format!("{c}photo.jpg"),
                format!("pho{c}to.jpg"),
                format!("photo{c}.jpg"),
                format!("photo.j{c}pg"),
                format!("photo.jpg{c}"),
            ] {
                refused(&text);
            }
        }
        // It would read "photo_exe.jpg".
        refused("photo_\u{202e}gpj.exe");
    }

    #[test]
    fn invisible_characters_cannot_disguise_an_ending() {
        for c in [
            '\u{ad}',
            '\u{200b}',
            '\u{200c}',
            '\u{200d}',
            '\u{2060}',
            '\u{2800}',
            '\u{3164}',
            '\u{fe0f}',
            '\u{feff}',
            '\u{e0041}',
        ] {
            name(&format!("pho{c}to.jpg"));
            refused(&format!("photo.{c}jpg"));
            refused(&format!("photo.jp{c}g"));
            refused(&format!("photo.jpg{c}"));
            // Require visible content before the extension.
            refused(&format!("{c}.jpg"));
            refused(&c.to_string());
            refused(&format!("{c} {c}"));
        }
    }

    #[test]
    fn dots_and_spaces_at_the_edges_are_refused() {
        for text in [
            ".hidden",
            "..photo.jpg",
            "...",
            "photo.jpg.",
            "photo.jpg ",
            "photo.exe. .",
            "photo.",
            " photo.jpg",
            " ",
            "\u{a0}photo.jpg",
            "photo.jpg\u{a0}",
            "photo.jpg\u{3000}",
        ] {
            refused(text);
        }
    }

    #[test]
    fn device_names_are_refused() {
        for device in [
            "CON",
            "PRN",
            "AUX",
            "NUL",
            "CONIN$",
            "CONOUT$",
            "COM0",
            "COM1",
            "COM9",
            "LPT1",
            "LPT9",
            "COM\u{b9}",
            "COM\u{b2}",
            "LPT\u{b3}",
        ] {
            for text in [
                device.to_owned(),
                device.to_lowercase(),
                format!("{device}.txt"),
                format!("{device}.tar.gz"),
                format!("{device} .txt"),
                format!("{device}  ..txt"),
            ] {
                refused(&text);
            }
            name(&format!("my {device}.txt"));
            name(&format!("{device}x.txt"));
        }
        refused("desktop.ini");
        refused("Desktop.INI");
    }

    #[test]
    fn every_copy_of_the_longest_name_fits() {
        assert_eq!(FileName::MAX_BYTES, 249);
        for (letter, count) in [("a", 245), ("\u{e9}", 122), ("\u{1f600}", 61)] {
            let text = letter.repeat(count) + ".txt";
            let longest = "x".repeat(FileName::MAX_BYTES - text.len()) + &text;
            for copy in name(&longest).candidates() {
                assert!(copy.len() <= 255 && copy.encode_utf16().count() <= 255);
            }
            refused(&("x".to_owned() + &longest));
        }
        refused(&"a".repeat(1 << 20));
    }

    #[test]
    fn copies_are_numbered_before_the_ending() {
        for (text, second, last) in [
            ("photo.jpg", "photo (2).jpg", "photo (999).jpg"),
            ("photo (2).jpg", "photo (2) (2).jpg", "photo (2) (999).jpg"),
            (
                "archive.tar.gz",
                "archive.tar (2).gz",
                "archive.tar (999).gz",
            ),
            ("README", "README (2)", "README (999)"),
            (
                "invoice.pdf .exe",
                "invoice.pdf  (2).exe",
                "invoice.pdf  (999).exe",
            ),
        ] {
            let file = name(text);
            let all: Vec<_> = file.candidates().collect();
            assert_eq!((all[0].as_str(), all[1].as_str()), (text, second));
            assert_eq!(all.last().unwrap(), last);
            assert_eq!(all.len(), 999);
            assert_eq!(all.iter().collect::<HashSet<_>>().len(), 999);
            for copy in &all {
                assert_eq!(Path::new(copy).extension(), Path::new(text).extension());
                assert_eq!(name(copy).as_str(), copy);
            }
        }
    }

    #[test]
    fn the_end_of_a_name_is_always_shown() {
        for (text, start, end) in [
            ("photo.jpg", "photo", ".jpg"),
            ("archive.tar.gz", "archive.tar", ".gz"),
            ("README", "README", ""),
            ("invoice.pdf          .exe", "invoice.pdf          ", ".exe"),
            ("a.settingcontent-ms", "a", ".settingcontent-ms"),
            ("a.searchConnector-ms", "a", ".searchConnector-ms"),
            ("a.12345678901234567890", "a.", "12345678901234567890"),
            (
                "a.\u{e9}2345678901234567890\u{1f600}",
                "a.\u{e9}",
                "2345678901234567890\u{1f600}",
            ),
        ] {
            assert_eq!(name(text).shown(), (start, end));
        }
    }

    #[test]
    fn an_accepted_name_is_a_single_plain_file() {
        let letters = [
            'a', 'C', '.', ' ', '/', '\\', ':', '\u{202e}', '\u{200d}', '\n',
        ];
        let mut accepted = 0;
        for number in 0..100_000_usize {
            let text: String = (0..5)
                .map(|i| letters[number / 10_usize.pow(i) % 10])
                .collect();
            let Ok(file) = FileName::new(&text) else {
                continue;
            };
            accepted += 1;
            assert_eq!(file.as_str(), text);
            assert_eq!(Path::new(&text).file_name(), Some(text.as_ref()));
            assert_eq!(Path::new(&text).components().count(), 1);
            assert_eq!(text.trim_end_matches(['.', ' ']), text);
            assert!(!text.contains(['/', '\\', ':', '\u{202e}', '\n']));
            let (start, end) = file.shown();
            assert_eq!(format!("{start}{end}"), text);
        }
        assert_eq!(accepted, 824);
    }
}
