//! Resolve MP4 sample offsets and presentation times, including edit lists
//! and track rotation. `Clip::check` validates the result before decoding.
use crate::preflight;
use crate::samples::{Clip, Result, Sample, Sound, Turn, Video, aac_rate, dimensions};
use re_mp4::{Mp4, StsdBoxContent, TkhdBox, TrakBox};

#[cfg(panic = "abort")]
compile_error!("a panic in the container reader must not end the service");

/// The author of the file wants this track played.
const ENABLED: u32 = 1;
/// Object type of MPEG-4 audio, and its low complexity profile.
const MPEG4_AUDIO: u8 = 0x40;
const LOW_COMPLEXITY: u8 = 2;

pub fn read(data: &[u8]) -> Result<Clip> {
    let header = preflight::header(data)?;
    // The reader indexes the tables without checking that they cover each other.
    let movie = std::panic::catch_unwind(|| Mp4::read_bytes(&header));
    let movie = movie.map_err(|_| "tables")?.map_err(|_| "header")?;
    if movie.tracks().len() != movie.moov.traks.len() {
        return Err("track numbers");
    }
    let (mut video, mut sound) = (None, None);
    for track in &movie.moov.traks {
        if track.tkhd.flags & ENABLED == 0 {
            continue;
        }
        match &track.mdia.hdlr.handler_type.value {
            b"vide" if video.is_none() => video = Some(read_video(&movie, track)?),
            // Playing a clip without its sound would mislead, so this has to work.
            b"soun" if sound.is_none() => sound = Some(read_sound(&movie, track)?),
            _ => {}
        }
    }
    let (video, length_us) = video.ok_or("no video")?;
    Ok(Clip {
        video,
        sound,
        length_us,
    })
}

fn read_video(movie: &Mp4, track: &TrakBox) -> Result<(Video, i64)> {
    let StsdBoxContent::Avc1(format) = &track.mdia.minf.stbl.stsd.contents else {
        return Err("video codec");
    };
    let config = &format.avcc.contents;
    if config.length_size_minus_one != 3 {
        return Err("unit length");
    }
    let sequence = config.sequence_parameter_sets.iter();
    let sequence: Vec<_> = sequence.map(|set| set.bytes.clone()).collect();
    let picture = config.picture_parameter_sets.iter();
    let picture = picture.map(|set| set.bytes.clone()).collect();
    let (width, height) = dimensions(sequence.first().ok_or("parameter sets")?)?;
    let header = &track.tkhd;
    if !square_pixels(
        [width, height],
        [header.width.value(), header.height.value()],
    ) {
        return Err("pixel shape");
    }
    let (samples, end_us) = place(movie, track)?;
    let video = Video {
        width,
        height,
        turn: turn(header)?,
        sequence,
        picture,
        samples,
    };
    Ok((video, end_us))
}

/// The header may state another size, but only with the same proportions. Both
/// sides can be rounded by a pixel.
fn square_pixels(stored: [u16; 2], shown: [u16; 2]) -> bool {
    let [width, height] = stored.map(u32::from);
    let [shown_width, shown_height] = shown.map(u32::from);
    (shown_width * height).abs_diff(shown_height * width) <= width + height
}

fn turn(header: &TkhdBox) -> Result<Turn> {
    let matrix = &header.matrix;
    const ONE: i32 = 0x1_0000;
    const BACK: i32 = -ONE;
    // `u` and `v` belong to the projection, `x` and `y` move the picture.
    match (matrix.a, matrix.b, matrix.c, matrix.d) {
        _ if matrix.u != 0 || matrix.v != 0 => Err("transformed picture"),
        (ONE, 0, 0, ONE) => Ok(Turn::None),
        (0, ONE, BACK, 0) => Ok(Turn::Quarter),
        (BACK, 0, 0, BACK) => Ok(Turn::Half),
        (0, BACK, ONE, 0) => Ok(Turn::ThreeQuarters),
        _ => Err("transformed picture"),
    }
}

fn read_sound(movie: &Mp4, track: &TrakBox) -> Result<Sound> {
    let StsdBoxContent::Mp4a(format) = &track.mdia.minf.stbl.stsd.contents else {
        return Err("sound codec");
    };
    let decoder = &format
        .esds
        .as_ref()
        .ok_or("sound codec")?
        .es_desc
        .dec_config;
    let config = &decoder.dec_specific;
    if decoder.object_type_indication != MPEG4_AUDIO || config.profile != LOW_COMPLEXITY {
        return Err("sound codec");
    }
    Ok(Sound {
        rate: aac_rate(config.freq_index).ok_or("sound format")?,
        channels: config.chan_conf,
        samples: place(movie, track)?.0,
    })
}

/// Samples on the time line of the movie, and the end of the last one.
fn place(movie: &Mp4, track: &TrakBox) -> Result<(Vec<Sample>, i64)> {
    let table = &track.mdia.minf.stbl;
    let mut offsets = table.ctts.iter().flat_map(|table| &table.entries);
    let first_offset = offsets.clone().next().map_or(0, |run| run.sample_offset);
    // The reader counts an empty run as one sample and knows only one format.
    if table.stts.entries.iter().any(|run| run.sample_count == 0)
        || offsets.any(|run| run.sample_count == 0)
        || table
            .stsc
            .entries
            .iter()
            .any(|run| run.samples_per_chunk == 0 || run.sample_description_index != 1)
    {
        return Err("tables");
    }
    let samples = &movie.tracks()[&track.tkhd.track_id].samples;
    let first = samples.first().ok_or("sample count")?;
    // The reader moved all times to let the earliest one be zero. Edit lists refer
    // to the original times, and the first sample was decoded at zero.
    let moved = i64::from(first_offset) - first.composition_timestamp;
    let edit = Edit::read(track, movie.moov.mvhd.timescale)?;
    let scale = track.mdia.mdhd.timescale;
    let from = i128::from(moved) - i128::from(edit.from);

    let mut end_us = 0;
    let mut placed = Vec::with_capacity(samples.len());
    for sample in samples {
        let start = usize::try_from(sample.offset).ok();
        let size = usize::try_from(sample.size).ok();
        let start = start.ok_or("range")?;
        let end = size.and_then(|size| start.checked_add(size));
        let at = i128::from(sample.composition_timestamp) + from;
        let until = micros(at + i128::from(sample.duration), scale)?;
        end_us = end_us.max(until.saturating_add(edit.delay_us));
        placed.push(Sample {
            bytes: start..end.ok_or("range")?,
            at_us: micros(at, scale)?.saturating_add(edit.delay_us),
            key: sample.is_sync,
        });
    }
    let edit_end = edit.delay_us.saturating_add(edit.length_us);
    Ok((placed, end_us.min(edit_end)))
}

fn micros(ticks: i128, scale: u32) -> Result<i64> {
    let time = (ticks * 1_000_000).checked_div(scale.into());
    time.and_then(|time| time.try_into().ok()).ok_or("time")
}

/// Position of a track on the time line of the movie.
struct Edit {
    /// Media time of the first presented sample.
    from: i64,
    delay_us: i64,
    length_us: i64,
}

impl Edit {
    /// One part at normal speed, after an optional pause.
    fn read(track: &TrakBox, movie_scale: u32) -> Result<Self> {
        let mut edit = Self {
            from: 0,
            delay_us: 0,
            length_us: i64::MAX,
        };
        let Some(list) = track.edts.as_ref().and_then(|edits| edits.elst.as_ref()) else {
            return Ok(edit);
        };
        let count = list.entries.len();
        for (index, part) in list.entries.iter().enumerate() {
            if (part.media_rate, part.media_rate_fraction) != (1, 0) {
                return Err("playback speed");
            }
            let length_us = micros(part.segment_duration.into(), movie_scale)?;
            // The reader leaves out the sign of the short form.
            let from = if list.version == 1 {
                part.media_time as i64
            } else {
                (part.media_time as i32).into()
            };
            match from {
                -1 if index == 0 && count == 2 => edit.delay_us = length_us,
                0.. if index + 1 == count => {
                    edit.from = from;
                    // Zero stands for the rest of the media.
                    if length_us > 0 {
                        edit.length_us = length_us;
                    }
                }
                _ => return Err("edited time line"),
            }
        }
        Ok(edit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIP: &[u8] = include_bytes!("../tests/clip.mp4");
    const ONE: u32 = 0x1_0000;

    /// Position after the kind of a box. The first track is the video.
    fn body(kind: &[u8; 4], track: usize) -> usize {
        let mut found = CLIP.windows(4).enumerate().filter(|(_, w)| w == kind);
        found.nth(track).unwrap().0 + 4
    }

    fn with(at: usize, fields: &[u32]) -> Vec<u8> {
        let mut data = CLIP.to_vec();
        let bytes: Vec<_> = fields
            .iter()
            .flat_map(|field| field.to_be_bytes())
            .collect();
        data[at..at + bytes.len()].copy_from_slice(&bytes);
        data
    }

    fn refusal(data: &[u8]) -> &'static str {
        read(data).err().expect("the clip has to be refused")
    }

    /// The clip with other contents in the last box of a path.
    fn replaced(path: &[&[u8; 4]], fields: &[u32]) -> Vec<u8> {
        let size = |kind| {
            let at = body(kind, 0) - 8;
            (at, u32::from_be_bytes(*CLIP[at..].first_chunk().unwrap()))
        };
        let (start, old) = size(path[path.len() - 1]);
        let mut data = CLIP.to_vec();
        for kind in path {
            let (at, whole) = size(kind);
            let new = whole + 8 + fields.len() as u32 * 4 - old;
            data[at..at + 4].copy_from_slice(&new.to_be_bytes());
        }
        let bytes = fields.iter().flat_map(|field| field.to_be_bytes());
        data.splice(start + 8..start + old as usize, bytes);
        data
    }

    fn edited(fields: &[u32]) -> Vec<u8> {
        replaced(&[b"moov", b"trak", b"edts", b"elst"], fields)
    }

    #[test]
    fn a_clip_has_all_samples_on_its_time_line() {
        let clip = read(CLIP).unwrap();
        assert_eq!(clip.check(CLIP), Ok(()));
        let video = &clip.video;
        assert_eq!(
            (video.width, video.height, video.turn),
            (64, 48, Turn::None)
        );
        assert_eq!((video.samples.len(), clip.length_us), (20, 666_666));
        let times: Vec<_> = video.samples[..5].iter().map(|s| s.at_us).collect();
        assert_eq!(times, [0, 133_333, 66_666, 33_333, 100_000]);
        let keys: Vec<_> = video.samples.iter().map(|s| s.key).collect();
        assert!(keys[0] && keys[1..].iter().all(|key| !key));
        // Both tracks use one chunk without gaps.
        let sound = clip.sound.unwrap();
        assert_eq!((sound.rate, sound.channels), (48_000, 2));
        assert_eq!(sound.samples.len(), 34);
        for (samples, start) in [(&video.samples, 0xc00), (&sound.samples, 0x2c)] {
            assert_eq!(samples[0].bytes.start, start);
            assert!(
                samples
                    .windows(2)
                    .all(|s| s[0].bytes.end == s[1].bytes.start)
            );
        }
        // The encoder's delay lies before the start.
        assert_eq!(sound.samples[0].at_us, -44_000);
        assert_eq!(sound.samples[33].at_us, 660_000);
    }

    #[test]
    fn one_part_after_an_optional_pause_is_the_only_edit() {
        const END: u32 = u32::MAX;
        let first = |fields: &[u32]| {
            let clip = read(&edited(fields)).unwrap();
            (clip.video.samples[0].at_us, clip.length_us)
        };
        assert_eq!(first(&[0, 1, 32_000, 40, ONE]), (0, 666_666));
        assert_eq!(first(&[0, 1, 0, 40, ONE]), (0, 666_666));
        assert_eq!(first(&[0, 1, 4_800, 140, ONE]), (-166_666, 100_000));
        let pause = [0, 2, 24_000, END, ONE, 32_000, 40, ONE];
        assert_eq!(first(&pause), (500_000, 1_166_666));
        let long = [1 << 24, 2, 0, 24_000, END, END, ONE, 0, 32_000, 0, 40, ONE];
        assert_eq!(first(&long), (500_000, 1_166_666));

        for speed in [0, ONE / 2, ONE * 2, ONE + 1] {
            let fields = [0, 1, 32_000, 40, speed];
            assert_eq!(refusal(&edited(&fields)), "playback speed");
        }
        for fields in [
            &[0, 1, 32_000, END, ONE][..],
            &[0, 1, 32_000, END - 1, ONE],
            &[0, 2, 4_800, 40, ONE, 4_800, 400, ONE],
            &[0, 2, 4_800, 40, ONE, 4_800, END, ONE],
            &[0, 3, 1, END, ONE, 1, END, ONE, 4_800, 40, ONE],
        ] {
            assert_eq!(refusal(&edited(fields)), "edited time line");
        }
        // No arithmetic on extreme times leaves its range.
        let far = [1 << 24, 1, END, END, END >> 1, END, ONE];
        assert_eq!(refusal(&edited(&far)), "time");
    }

    #[test]
    fn tables_that_do_not_fit_together_are_refused() {
        let count = body(b"stts", 0) + 8;
        let chunk = body(b"stsc", 0) + 12;
        let shift = body(b"ctts", 0) + 8;
        // The last two make the reader leave its tables.
        for (at, value) in [
            (count, 0),
            (shift, 0),
            (chunk, 0),
            (chunk + 4, 2),
            (count, 10),
            (chunk, 5),
        ] {
            assert_eq!(refusal(&with(at, &[value])), "tables", "{value} at {at}");
        }
        // These would only shift times or positions.
        let table = |kind, fields: &[u32]| {
            let path = [b"moov", b"trak", b"mdia", b"minf", b"stbl", kind];
            read(&replaced(&path, fields)).map(|clip| clip.length_us)
        };
        assert_eq!(table(b"stts", &[0, 2, 5, 20, 15, 20]), Ok(666_666));
        assert_eq!(table(b"stts", &[0, 3, 5, 20, 0, 20, 15, 20]), Err("tables"));
        assert_eq!(table(b"stsc", &[0, 2, 1, 20, 1, 2, 1, 1]), Ok(666_666));
        assert_eq!(table(b"stsc", &[0, 2, 1, 20, 1, 2, 0, 1]), Err("tables"));
        let scale = body(b"mdhd", 0) + 12;
        assert_eq!(refusal(&with(scale, &[0])), "time");
    }

    #[test]
    fn rotation_and_shape_come_from_the_track() {
        let header = body(b"tkhd", 0);
        let (matrix, size) = (header + 40, header + 76);
        let back = ONE.wrapping_neg();
        for (fields, turn) in [
            ([0, ONE, 0, back, 0], Turn::Quarter),
            ([back, 0, 0, 0, back], Turn::Half),
            ([0, back, 0, ONE, 0], Turn::ThreeQuarters),
        ] {
            assert_eq!(read(&with(matrix, &fields)).unwrap().video.turn, turn);
        }
        for fields in [
            [back, 0, 0, 0, ONE],
            [ONE * 2, 0, 0, 0, ONE * 2],
            [ONE, 0, 1, 0, ONE],
        ] {
            assert_eq!(refusal(&with(matrix, &fields)), "transformed picture");
        }
        assert!(read(&with(size, &[128 * ONE, 96 * ONE])).is_ok());
        assert_eq!(refusal(&with(size, &[128 * ONE, 48 * ONE])), "pixel shape");
        assert!(square_pixels([1920, 1080], [853, 480]));
        assert!(!square_pixels([1440, 1080], [1920, 1080]));
    }

    #[test]
    fn a_clip_needs_supported_tracks() {
        let [video, sound] = [0, 1].map(|track| body(b"tkhd", track));
        assert_eq!(refusal(&with(video, &[0])), "no video");
        assert!(read(&with(sound, &[0])).unwrap().sound.is_none());
        assert_eq!(refusal(&with(sound + 12, &[1])), "track numbers");

        let format = |at: usize, kind: &[u8; 4]| with(at - 4, &[u32::from_be_bytes(*kind)]);
        assert_eq!(refusal(&format(body(b"avc1", 0), b"hvc1")), "video codec");
        assert_eq!(refusal(&format(body(b"mp4a", 0), b"alac")), "sound codec");

        let details = body(b"esds", 0);
        let object = CLIP[details..].windows(2).position(|w| w == [0x40, 0x14]);
        let config = CLIP[details..].windows(2).position(|w| w == [0x11, 0x90]);
        let change = |at: Option<usize>, bytes: [u8; 2]| {
            let mut data = CLIP.to_vec();
            data[details + at.unwrap()..][..2].copy_from_slice(&bytes);
            data
        };
        let mut short = CLIP.to_vec();
        short[body(b"avcC", 0) + 4] = 0xfd;
        assert_eq!(refusal(&short), "unit length");
        assert_eq!(refusal(&change(object, [0x6b, 0x14])), "sound codec");
        // High efficiency, 64 kHz and six channels.
        assert_eq!(refusal(&change(config, [0x29, 0x90])), "sound codec");
        assert_eq!(refusal(&change(config, [0x11, 0x10])), "sound format");
        let six = change(config, [0x11, 0xb0]);
        assert_eq!(read(&six).unwrap().check(&six), Err("sound format"));
    }

    #[test]
    fn damaged_clips_are_read_without_a_panic() {
        let moov = body(b"moov", 0);
        let mut state = 7u64;
        let mut random = |below: usize| {
            state = state.wrapping_mul(6_364_136_223_846_793_005);
            state = state.wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize % below
        };
        let mut accepted = 0;
        for _ in 0..5_000 {
            let mut data = CLIP.to_vec();
            for _ in 0..=random(3) {
                data[moov + random(CLIP.len() - moov)] = random(256) as u8;
            }
            accepted += usize::from(read(&data).is_ok_and(|clip| clip.check(&data).is_ok()));
        }
        assert!((500..4_500).contains(&accepted), "{accepted}");
    }
}
