//! Profile keybindings. Action numbers survive a round trip through clients
//! that do not yet recognize them. The UI decides which actions it can bind.

use super::{IncompleteHistory, KeyEntry, Reader, Result};

const MAX_ENTRIES: usize = 32;
const MAX_CHARS: usize = 16;
const MODIFIERS: u8 = 0b1111;

pub(super) fn valid(entries: &[KeyEntry]) -> bool {
    entries.len() <= MAX_ENTRIES
        && entries.iter().enumerate().all(|(i, entry)| {
            entry.action != 0
                && entry.modifiers & !MODIFIERS == 0
                && (entry.modifiers == 0 || !entry.key.is_empty())
                && entry.key.len() <= MAX_CHARS * 4
                && entry.key.chars().count() <= MAX_CHARS
                && damson_core::frame::valid_line(&entry.key)
                && !entry.key.contains(['\u{200c}', '\u{200d}'])
                && !entries[..i].iter().any(|e| e.action == entry.action)
        })
}

pub(super) fn write(out: &mut Vec<u8>, entries: &[KeyEntry]) -> Result<()> {
    if entries.is_empty() || !valid(entries) {
        return Err(IncompleteHistory);
    }
    out.push(entries.len() as u8);
    for entry in entries {
        out.extend_from_slice(&entry.action.to_be_bytes());
        out.push(entry.modifiers);
        out.push(entry.key.len() as u8);
        out.extend_from_slice(entry.key.as_bytes());
    }
    Ok(())
}

pub(super) fn read(input: &mut Reader<'_>) -> Result<Vec<KeyEntry>> {
    let count = input.array::<1>()?[0] as usize;
    if !(1..=MAX_ENTRIES).contains(&count) {
        return Err(IncompleteHistory);
    }
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let action = u16::from_be_bytes(input.array()?);
        let [modifiers, len] = input.array()?;
        let key = std::str::from_utf8(input.take(len.into())?).map_err(|_| IncompleteHistory)?;
        entries.push(KeyEntry {
            action,
            modifiers,
            key: key.to_owned(),
        });
    }
    if !valid(&entries) {
        return Err(IncompleteHistory);
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(action: u16, modifiers: u8, name: &str) -> KeyEntry {
        KeyEntry {
            action,
            modifiers,
            key: name.to_owned(),
        }
    }

    #[test]
    fn overrides_include_explicit_clears_and_unknown_actions() {
        let entries = [key(1, 0, ""), key(9, 3, "m"), key(65535, 8, "PageUp")];
        let mut bytes = vec![];
        write(&mut bytes, &entries).unwrap();
        assert_eq!(read(&mut Reader(&bytes)).unwrap(), entries);
        for n in 0..bytes.len() {
            assert!(read(&mut Reader(&bytes[..n])).is_err());
        }
    }

    #[test]
    fn invalid_bindings_are_rejected_on_write_and_on_load() {
        let too_many = (1..=33).map(|id| key(id, 0, "F9")).collect();
        for bad in [
            vec![key(0, 0, "F1")],
            vec![key(9, 16, "F1")],
            vec![key(2, 1, "")],
            vec![key(9, 1, "m"), key(9, 0, "")],
            vec![key(7, 0, &"x".repeat(17))],
            vec![key(8, 2, "\n")],
            too_many,
        ] {
            assert!(!valid(&bad));
            let mut raw = vec![bad.len() as u8];
            for item in &bad {
                raw.extend_from_slice(&item.action.to_be_bytes());
                raw.extend_from_slice(&[item.modifiers, item.key.len() as u8]);
                raw.extend_from_slice(item.key.as_bytes());
            }
            assert!(read(&mut Reader(&raw)).is_err());
        }
        assert!(read(&mut Reader(&[1, 0, 1, 0, 1, 255])).is_err());
        assert!(read(&mut Reader(&[0])).is_err());
    }
}
