//! Bound MP4 table allocations and nesting before parsing. A constant sample
//! size can represent many samples without a per-sample entry. Every nested
//! box must advance the cursor and fit inside its parent.
use crate::samples::{MAX_SAMPLES, Result};

/// All tables of a track with 40,000 samples need less than 2 MiB.
const MAX_HEADER: usize = 4 * 1024 * 1024;
const MAX_BRANDS: usize = 1024;
/// Phones add tracks with metadata to picture and sound.
const MAX_TRACKS: usize = 16;
const MAX_BOXES: usize = 1024;
const MAX_EDITS: usize = 64;
/// Fields of a picture format before its boxes.
const PICTURE_FIELDS: usize = 78;

type Kind = [u8; 4];

/// Kind, start of the body and end of the first box, which lies within `data`.
fn first(data: &[u8]) -> Result<(Kind, usize, usize)> {
    let (size, rest) = data.split_first_chunk().ok_or("box size")?;
    let (kind, rest) = rest.split_first_chunk().ok_or("box size")?;
    let (size, body) = match u32::from_be_bytes(*size) {
        1 => {
            let size = rest.first_chunk().ok_or("box size")?;
            (u64::from_be_bytes(*size), 16)
        }
        size => (size.into(), 8),
    };
    // Zero stands for the rest of the file, which only a stream needs.
    match usize::try_from(size) {
        Ok(end) if (body..=data.len()).contains(&end) => Ok((*kind, body, end)),
        _ => Err("box size"),
    }
}

/// Copy the file type and movie boxes of a nonfragmented MP4. Mark unused
/// boxes as `free` to skip them without changing offsets into `data`.
pub fn header(data: &[u8]) -> Result<Vec<u8>> {
    let mut left = Left {
        boxes: MAX_BOXES,
        tracks: MAX_TRACKS,
    };
    let (kind, _, brands) = first(data)?;
    if &kind != b"ftyp" || brands > MAX_BRANDS {
        return Err("file type");
    }
    let (brands, mut rest) = data.split_at(brands);
    let mut movie = None;
    while !rest.is_empty() {
        left.count_box()?;
        let (kind, body, end) = first(rest)?;
        match &kind {
            b"moov" if movie.is_none() => movie = Some((&rest[..end], body)),
            b"moov" => return Err("two movies"),
            b"moof" | b"styp" | b"sidx" => return Err("fragments"),
            _ => {}
        }
        rest = &rest[end..];
    }
    let (movie, body) = movie.ok_or("movie")?;
    if movie.len() > MAX_HEADER {
        return Err("movie");
    }
    let mut header = [brands, movie].concat();
    left.clean(b"moov", &mut header[brands.len() + body..])?;
    Ok(header)
}

struct Left {
    boxes: usize,
    tracks: usize,
}

impl Left {
    fn count_box(&mut self) -> Result<()> {
        self.boxes = self.boxes.checked_sub(1).ok_or("too many boxes")?;
        Ok(())
    }

    /// Only the listed parents are entered, so the depth is fixed.
    fn clean(&mut self, parent: &Kind, mut rest: &mut [u8]) -> Result<()> {
        while !rest.is_empty() {
            self.count_box()?;
            let (kind, start, end) = first(rest)?;
            let (item, after) = rest.split_at_mut(end);
            rest = after;
            let (head, body) = item.split_at_mut(start);
            match (parent, &kind) {
                (b"moov", b"mvex" | b"cmov") => return Err("fragments"),
                (b"moov", b"trak") => {
                    self.tracks = self.tracks.checked_sub(1).ok_or("too many tracks")?;
                    self.clean(&kind, body)?;
                }
                (b"trak", b"mdia" | b"edts")
                | (b"mdia", b"minf")
                | (b"minf", b"stbl" | b"dinf") => self.clean(&kind, body)?,
                (b"moov", b"mvhd") | (b"trak", b"tkhd") | (b"mdia", b"mdhd" | b"hdlr") => {}
                (b"dinf", b"dref") | (b"stbl", b"stsd") => {
                    let formats = body.get_mut(8..).ok_or("table")?;
                    self.clean(&kind, formats)?;
                }
                (b"stsd", b"avc1") => {
                    let boxes = body.get_mut(PICTURE_FIELDS..).ok_or("picture format")?;
                    self.clean(&kind, boxes)?;
                }
                // Some writers end the format with four zero bytes.
                (b"avc1", b"avcC") => return Ok(()),
                (b"stsd", b"mp4a") => {}
                (b"stbl", b"stsz") => {
                    // One size for all samples leaves out the entries.
                    let entry = if number(body, 4)? == 0 { 4 } else { 0 };
                    table(body, 8, entry, MAX_SAMPLES)?;
                }
                (b"stbl", b"stco" | b"stss") => table(body, 4, 4, MAX_SAMPLES)?,
                (b"stbl", b"stts" | b"ctts" | b"co64") => table(body, 4, 8, MAX_SAMPLES)?,
                (b"stbl", b"stsc") => table(body, 4, 12, MAX_SAMPLES)?,
                (b"edts", b"elst") => {
                    let long = body.first() == Some(&1);
                    table(body, 4, if long { 20 } else { 12 }, MAX_EDITS)?;
                }
                // The reader would play the clip as if it had no edits.
                (b"edts", _) => return Err("edit list"),
                _ => head[4..8].copy_from_slice(b"free"),
            }
        }
        Ok(())
    }
}

fn number(body: &[u8], at: usize) -> Result<usize> {
    let bytes = body.get(at..).and_then(|b| b.first_chunk());
    Ok(u32::from_be_bytes(*bytes.ok_or("table")?) as usize)
}

/// The count at this position fits the limit and the box.
fn table(body: &[u8], at: usize, entry: usize, most: usize) -> Result<()> {
    let count = number(body, at)?;
    if count <= most && count * entry <= body.len() - at - 4 {
        Ok(())
    } else {
        Err("table")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIP: &[u8] = include_bytes!("../tests/clip.mp4");

    /// Position after the kind of the first box of this kind.
    fn body(kind: &Kind) -> usize {
        CLIP.windows(4).position(|w| w == kind).unwrap() + 4
    }

    fn with(at: usize, bytes: &[u8]) -> Vec<u8> {
        let mut data = CLIP.to_vec();
        data[at..at + bytes.len()].copy_from_slice(bytes);
        data
    }

    fn joined(kind: &Kind, body: &[u8]) -> Vec<u8> {
        let size = (body.len() as u32 + 8).to_be_bytes();
        [&size[..], kind, body].concat()
    }

    fn movie(inside: &[u8]) -> Result<Vec<u8>> {
        header(&[joined(b"ftyp", &[]), joined(b"moov", inside)].concat())
    }

    fn check(data: &[u8]) -> Result<()> {
        header(data).map(|_| ())
    }

    /// Kinds of all boxes in a prepared header, as the reader enters them.
    fn kinds(data: &[u8], parent: &Kind, found: &mut Vec<String>) {
        let mut rest = data;
        while !rest.is_empty() {
            let (kind, start, end) = first(rest).unwrap();
            found.push(format!("{}/{}", parent.escape_ascii(), kind.escape_ascii()));
            let skip = match &kind {
                b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"dinf" | b"edts" => Some(0),
                b"stsd" | b"dref" => Some(8),
                b"avc1" => Some(PICTURE_FIELDS),
                _ => None,
            };
            if let Some(skip) = skip {
                kinds(&rest[start + skip..end], &kind, found);
            } else if &kind == b"avcC" {
                return;
            }
            rest = &rest[end..];
        }
    }

    #[test]
    fn the_reader_only_gets_boxes_it_needs() {
        let clean = header(CLIP).unwrap();
        let moov = body(b"moov") - 8;
        let mut found = Vec::new();
        kinds(&clean, b"file", &mut found);
        let mut other = found.clone();
        other.retain(|k| !k.ends_with("/free"));
        other.sort();
        other.dedup();
        let expected = "avc1/avcC dinf/dref edts/elst file/ftyp file/moov mdia/hdlr mdia/mdhd \
            mdia/minf minf/dinf minf/stbl moov/mvhd moov/trak stbl/ctts stbl/stco stbl/stsc \
            stbl/stsd stbl/stss stbl/stsz stbl/stts stsd/avc1 stsd/mp4a trak/edts trak/mdia \
            trak/tkhd";
        assert_eq!(other.join(" "), expected);
        assert!(found.iter().any(|k| k == "minf/free"));
        assert!(found.iter().any(|k| k == "dref/free"));
        // Nothing but names changed.
        let original = [&CLIP[..28], &CLIP[moov..]].concat();
        assert_eq!(clean.len(), original.len());
        let changed = |i: usize| clean[i..i + 4] != original[i..i + 4];
        let names = (0..clean.len() - 4).filter(|i| changed(*i) && &clean[*i..*i + 4] == b"free");
        let mut restored = clean.clone();
        for at in names {
            restored[at..at + 4].copy_from_slice(&original[at..at + 4]);
        }
        assert_eq!(restored, original);
    }

    #[test]
    fn counts_are_limited_even_without_entries() {
        let sizes = body(b"stsz");
        let same_size = |count: u32| {
            let fields = [100, count].map(u32::to_be_bytes).concat();
            check(&with(sizes + 4, &fields))
        };
        assert_eq!(same_size(MAX_SAMPLES as u32), Ok(()));
        assert_eq!(same_size(MAX_SAMPLES as u32 + 1), Err("table"));
        assert_eq!(same_size(u32::MAX), Err("table"));
        for (kind, at) in [
            (b"stsz", 8),
            (b"stts", 4),
            (b"ctts", 4),
            (b"stsc", 4),
            (b"stco", 4),
            (b"stss", 4),
            (b"elst", 4),
        ] {
            let at = body(kind) + at;
            let count = u32::from_be_bytes(*CLIP[at..].first_chunk().unwrap());
            for more in [count + 1, 39_999, u32::MAX] {
                let result = check(&with(at, &more.to_be_bytes()));
                assert_eq!(result, Err("table"), "{} {more}", kind.escape_ascii());
            }
        }
        // Version 1 edits require wider time fields than version 0.
        assert_eq!(check(&with(body(b"elst"), &[1])), Err("table"));
        // More entries than allowed, all of them present.
        for (kind, entry) in [(b"stco", 4), (b"co64", 8), (b"stsc", 12)] {
            let table = |count: usize| {
                let fields = [0, count as u32].map(u32::to_be_bytes).concat();
                let table = joined(kind, &[fields, vec![0; count * entry]].concat());
                let parents = [b"stbl", b"minf", b"mdia", b"trak"];
                movie(
                    &parents
                        .iter()
                        .fold(table, |inside, kind| joined(kind, &inside)),
                )
            };
            assert!(table(MAX_SAMPLES).is_ok());
            assert_eq!(table(MAX_SAMPLES + 1), Err("table"));
        }
    }

    #[test]
    fn boxes_stay_within_their_parent() {
        for kind in [
            b"moov", b"trak", b"mdia", b"minf", b"dinf", b"dref", b"url ", b"stbl", b"stsd",
            b"avc1", b"avcC", b"stsz", b"edts", b"elst",
        ] {
            let size = body(kind) - 8;
            let real = u32::from_be_bytes(*CLIP[size..].first_chunk().unwrap());
            // The parser stops after the AVC configuration box.
            let larger = if kind == b"avcC" { 1000 } else { real + 1 };
            for wrong in [0, 1, 7, larger, u32::MAX] {
                let result = check(&with(size, &wrong.to_be_bytes()));
                assert!(result.is_err(), "{} {wrong}", kind.escape_ascii());
            }
        }
        assert!((0..CLIP.len()).all(|end| check(&CLIP[..end]).is_err()));
        // The long form of a size, valid and too large.
        let long = |size: u64| {
            let head = [&1u32.to_be_bytes()[..], b"free", &size.to_be_bytes()].concat();
            check(&[CLIP, &head, &[0; 4]].concat())
        };
        assert_eq!(long(20), Ok(()));
        for wrong in [0, 15, 19, 21, u64::MAX] {
            assert!(long(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn fragments_and_crowded_files_are_refused() {
        for kind in [b"moof", b"styp", b"sidx"] {
            let data = [CLIP, &joined(kind, &[])].concat();
            assert_eq!(check(&data), Err("fragments"));
        }
        let twice = [CLIP, &joined(b"moov", &[])].concat();
        assert_eq!(check(&twice), Err("two movies"));
        assert_eq!(check(&CLIP[28..]), Err("file type"));
        let brands = joined(b"ftyp", &[0; MAX_BRANDS]);
        assert_eq!(check(&[&brands, CLIP].concat()), Err("file type"));
        assert_eq!(check(&joined(b"ftyp", &[])), Err("movie"));

        let refused = |inside: &[u8]| movie(inside).unwrap_err();
        assert_eq!(refused(&joined(b"mvex", &[])), "fragments");
        let edits = joined(b"edts", &joined(b"free", &[]));
        assert_eq!(refused(&joined(b"trak", &edits)), "edit list");
        let track = joined(b"trak", &[]);
        assert!(movie(&track.repeat(MAX_TRACKS)).is_ok());
        assert_eq!(refused(&track.repeat(MAX_TRACKS + 1)), "too many tracks");
        let free = joined(b"free", &[]);
        assert_eq!(refused(&free.repeat(MAX_BOXES)), "too many boxes");
        // Boxes in different parents share one limit.
        let crowded = joined(b"trak", &free.repeat(MAX_BOXES / 2));
        assert_eq!(refused(&crowded.repeat(2)), "too many boxes");
        let large = joined(b"free", &vec![0; MAX_HEADER]);
        assert_eq!(refused(&large), "movie");
    }

    #[test]
    fn damaged_headers_are_refused_or_stay_readable() {
        let moov = body(b"moov");
        let mut state = 1u64;
        let mut random = |below: usize| {
            state = state.wrapping_mul(6_364_136_223_846_793_005);
            state = state.wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize % below
        };
        let mut accepted = 0;
        for _ in 0..20_000 {
            let mut data = CLIP.to_vec();
            for _ in 0..=random(4) {
                data[moov + random(CLIP.len() - moov)] = random(256) as u8;
            }
            if let Ok(clean) = header(&data) {
                // Walks every parent of the reader without an error.
                kinds(&clean, b"file", &mut Vec::new());
                accepted += 1;
            }
        }
        assert!((1_000..19_000).contains(&accepted), "{accepted}");
    }
}
