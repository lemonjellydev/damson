//! Validate sample ranges against the original MP4 bytes and enforce limits
//! on timing, dimensions and codec parameters before native decoding.
use damson_preview::MAX_INPUT;
use damson_preview::playing::{self, BURST, BURST_US};
use std::ops::Range;

pub const MAX_LENGTH_US: i64 = playing::MAX_LENGTH_US as i64;
/// Longer side in pixels, for landscape and portrait.
const MAX_SIDE: u16 = 1920;
/// The Windows decoder needs this many pixels in both directions.
const MIN_SIDE: u32 = 48;
const MAX_PIXELS: u32 = 1920 * 1088;
const MAX_RATE: i64 = 60;
/// Frames or packets of one track. AAC at 48 kHz has 28,125 in ten minutes.
pub const MAX_SAMPLES: usize = 40_000;
const MAX_SAMPLE: usize = 4 * 1024 * 1024;
const MAX_CONFIG: usize = 1024;
const SECOND: i64 = 1_000_000;

/// The reason describes the structure only. It never contains file content.
pub type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone)]
pub struct Clip {
    pub video: Video,
    pub sound: Option<Sound>,
    pub length_us: i64,
}

#[derive(Clone)]
pub struct Video {
    /// Dimensions before `turn` is applied.
    pub width: u16,
    pub height: u16,
    pub turn: Turn,
    /// H.264 sequence and picture parameter sets.
    pub sequence: Vec<Vec<u8>>,
    pub picture: Vec<Vec<u8>>,
    /// In decoding order. The first sample decodes on its own.
    pub samples: Vec<Sample>,
}

/// AAC-LC with one or two channels.
#[derive(Clone)]
pub struct Sound {
    pub rate: u32,
    pub channels: u8,
    pub samples: Vec<Sample>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sample {
    pub bytes: Range<usize>,
    /// Presentation time in microseconds. Negative timestamps indicate preroll.
    pub at_us: i64,
    pub key: bool,
}

/// Clockwise rotation for display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    None,
    Quarter,
    Half,
    ThreeQuarters,
}

impl Clip {
    pub fn check(&self, data: &[u8]) -> Result<()> {
        let video = &self.video;
        if data.len() > MAX_INPUT || !(1..=MAX_LENGTH_US).contains(&self.length_us) {
            return Err("length");
        }
        let mut size = None;
        for (sets, kind) in [(&video.sequence, SEQUENCE), (&video.picture, PICTURE)] {
            if sets.is_empty() || sets.iter().map(Vec::len).sum::<usize>() > MAX_CONFIG {
                return Err("parameter sets");
            }
            for set in sets {
                if set.first().is_none_or(|unit| unit & 0x1f != kind) || divided(set) {
                    return Err("parameter sets");
                }
                if kind == SEQUENCE && *size.get_or_insert(dimensions(set)?) != dimensions(set)? {
                    return Err("dimensions");
                }
            }
        }
        if size != Some((video.width, video.height)) {
            return Err("dimensions");
        }
        check_samples(data, &video.samples)?;
        check_rate(&video.samples)?;
        if !video.samples[0].key {
            return Err("key frames");
        }
        let known = |unit: &[u8]| video.sequence.iter().any(|set| set == unit);
        for sample in &video.samples {
            check_units(&data[sample.bytes.clone()], known)?;
        }
        let Some(sound) = &self.sound else {
            return Ok(());
        };
        sound.config().ok_or("sound format")?;
        check_samples(data, &sound.samples)
    }
}

/// Supported AAC sampling frequencies in Hz, starting at MPEG-4 index 3.
const RATES: [u32; 5] = [48_000, 44_100, 32_000, 24_000, 22_050];
const FIRST_RATE: u8 = 3;

pub fn aac_rate(index: u8) -> Option<u32> {
    let index = index.checked_sub(FIRST_RATE)?;
    RATES.get(usize::from(index)).copied()
}

impl Sound {
    /// ISO/IEC 14496-3 `AudioSpecificConfig` for AAC-LC with 1,024 audio
    /// frames per packet and one or two channels.
    pub fn config(&self) -> Option<[u8; 2]> {
        let index = RATES.iter().position(|rate| *rate == self.rate)? as u8 + FIRST_RATE;
        let channels = Some(self.channels).filter(|count| (1..=2).contains(count))?;
        Some([2 << 3 | index >> 1, index << 7 | channels << 3])
    }
}

fn part<'a>(data: &'a [u8], range: &Range<usize>) -> Result<&'a [u8]> {
    data.get(range.clone())
        .filter(|part| !part.is_empty())
        .ok_or("range")
}

/// Count hidden frames as well, since showing a later one can depend on them.
fn check_rate(samples: &[Sample]) -> Result<()> {
    let mut times: Vec<_> = samples.iter().map(|s| s.at_us).collect();
    times.sort_unstable();
    let span = times[times.len() - 1] - times[0];
    let average = (times.len() as i64 - 1) * SECOND <= span * (MAX_RATE + 1);
    if average
        && times
            .windows(BURST)
            .all(|t| t[BURST - 1] - t[0] >= BURST_US.into())
    {
        Ok(())
    } else {
        Err("frame rate")
    }
}

fn check_samples(data: &[u8], samples: &[Sample]) -> Result<()> {
    if !(1..=MAX_SAMPLES).contains(&samples.len()) {
        return Err("sample count");
    }
    for sample in samples {
        if part(data, &sample.bytes)?.len() > MAX_SAMPLE {
            return Err("sample size");
        }
        if !(-MAX_LENGTH_US..=MAX_LENGTH_US).contains(&sample.at_us) {
            return Err("sample times");
        }
    }
    Ok(())
}

// H.264 unit types.
const SEQUENCE: u8 = 7;
const PICTURE: u8 = 8;
const SEQUENCE_EXTENSION: u8 = 13;
const SUBSET_SEQUENCE: u8 = 15;

/// A start code inside a unit, which H.264 rules out in section 7.4.1. The
/// Windows decoder would find another unit there that was never checked.
fn divided(unit: &[u8]) -> bool {
    unit.windows(3).any(|bytes| bytes == [0, 0, 1])
}

/// The limits were checked with the parameter sets of the file header. Refuse
/// samples that would replace them with other dimensions.
fn check_units(mut sample: &[u8], known: impl Fn(&[u8]) -> bool) -> Result<()> {
    while let Some((len, rest)) = sample.split_first_chunk() {
        let len = u32::from_be_bytes(*len) as usize;
        let (unit, rest) = rest.split_at_checked(len).ok_or("unit length")?;
        match unit.first().ok_or("unit length")? & 0x1f {
            SEQUENCE if !known(unit) => return Err("parameter sets"),
            SEQUENCE_EXTENSION | SUBSET_SEQUENCE => return Err("parameter sets"),
            _ if divided(unit) => return Err("start code"),
            _ => sample = rest,
        }
    }
    if sample.is_empty() {
        Ok(())
    } else {
        Err("unit length")
    }
}

/// Marks the start of a unit in a byte stream, ITU-T H.264 annex B.
#[cfg(any(windows, test))]
pub const START: [u8; 4] = [0, 0, 0, 1];

/// Replace the length before every unit with a start code. The sample has
/// passed `check_units`.
#[cfg(any(windows, test))]
pub fn start_codes(sample: &[u8]) -> Vec<u8> {
    let mut out = sample.to_vec();
    let mut rest = out.as_mut_slice();
    while let Some((len, units)) = rest.split_first_chunk_mut() {
        let size = u32::from_be_bytes(*len) as usize;
        *len = START;
        let Some((_, next)) = units.split_at_mut_checked(size) else {
            break;
        };
        rest = next;
    }
    out
}

/// Bits of a unit without its emulation prevention bytes.
struct Bits {
    bytes: Vec<u8>,
    at: usize,
}

impl Bits {
    fn new(unit: &[u8]) -> Self {
        let (mut bytes, mut zeros) = (Vec::with_capacity(unit.len()), 0);
        for byte in unit {
            if zeros >= 2 && *byte == 3 {
                zeros = 0;
                continue;
            }
            zeros = if *byte == 0 { zeros + 1 } else { 0 };
            bytes.push(*byte);
        }
        Self { bytes, at: 0 }
    }

    fn take(&mut self, count: usize) -> Result<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.bytes.get(self.at / 8).ok_or("truncated")?;
            value = value << 1 | u32::from(byte >> (7 - self.at % 8) & 1);
            self.at += 1;
        }
        Ok(value)
    }

    fn flag(&mut self) -> Result<bool> {
        self.take(1).map(|bit| bit == 1)
    }

    /// Unsigned Exp-Golomb code. No field that is read here needs 16 bits.
    fn code(&mut self) -> Result<u32> {
        for zeros in 0..16 {
            if self.flag()? {
                return Ok((1 << zeros) - 1 + self.take(zeros)?);
            }
        }
        Err("parameter sets")
    }
}

/// Read the coded and cropped dimensions from the H.264 sequence parameter
/// set. Bound both because the decoder allocates for the coded picture.
pub fn dimensions(set: &[u8]) -> Result<(u16, u16)> {
    let mut bits = Bits::new(set.get(1..).ok_or("parameter sets")?);
    let profile = bits.take(8)?;
    bits.take(16)?;
    bits.code()?;
    match profile {
        66 | 77 => {}
        // 4:2:0 with 8 bits. Encoders leave custom scaling matrices out.
        100 if bits.code()? == 1 && bits.code()? == 0 && bits.code()? == 0 => {
            if bits.take(2)? != 0 {
                return Err("picture format");
            }
        }
        _ => return Err("picture format"),
    }
    bits.code()?;
    match bits.code()? {
        0 => drop(bits.code()?),
        2 => {}
        _ => return Err("picture order"),
    }
    if bits.code()? > 16 {
        return Err("reference pictures");
    }
    bits.flag()?;
    let [width, height] = [bits.code()? + 1, bits.code()? + 1].map(|blocks| blocks * 16);
    if !bits.flag()? {
        return Err("interlaced");
    }
    bits.flag()?;
    let mut crop = [0; 4];
    if bits.flag()? {
        for side in &mut crop {
            *side = bits.code()? * 2;
        }
    }
    let [left, right, top, bottom] = crop;
    let side = |full: u32, cut: u32| {
        let left = full
            .checked_sub(cut)
            .filter(|n| *n >= MIN_SIDE && full <= MAX_SIDE.into());
        left.and_then(|n| u16::try_from(n).ok()).ok_or("dimensions")
    };
    let size = (side(width, left + right)?, side(height, top + bottom)?);
    if width * height > MAX_PIXELS {
        Err("dimensions")
    } else {
        Ok(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container;

    const DATA: &[u8] = include_bytes!("../tests/clip.mp4");

    fn refusal(data: &[u8], change: impl FnOnce(&mut Clip)) -> &'static str {
        let mut clip = container::read(DATA).unwrap();
        change(&mut clip);
        clip.check(data).expect_err("the clip has to be refused")
    }

    /// Sequence parameter set in the baseline profile.
    fn sequence(blocks: [u32; 2], crop: u32) -> Vec<u8> {
        let code = |value: u32| {
            let digits = format!("{:b}", value + 1);
            "0".repeat(digits.len() - 1) + &digits
        };
        // Set, frame numbers, order type 2, one reference, no gaps.
        let mut bits = [0, 0, 2, 1].map(code).concat() + "0";
        bits += &blocks.map(|n| code(n - 1)).concat();
        // Progressive, direct inference, cropped.
        bits += "111";
        bits += &[0, 0, 0, crop].map(code).concat();
        bits += "01";
        let mut out = vec![0x67, 66, 0, 30];
        for byte in bits.as_bytes().chunks(8) {
            let text = format!("{:0<8}", std::str::from_utf8(byte).unwrap());
            out.push(u8::from_str_radix(&text, 2).unwrap());
        }
        out
    }

    #[test]
    fn positions_outside_the_clip_or_the_limits_are_refused() {
        assert_eq!(container::read(DATA).unwrap().check(DATA), Ok(()));
        let end = DATA.len();
        #[expect(
            clippy::reversed_empty_ranges,
            reason = "a damaged table can contain one"
        )]
        let bad = [
            end..end + 1,
            end - 1..end + 1,
            9..9,
            9..8,
            usize::MAX - 1..usize::MAX,
        ];
        for range in bad {
            let r = || range.clone();
            assert_eq!(refusal(DATA, |c| c.video.samples[3].bytes = r()), "range");
            assert_eq!(
                refusal(DATA, |c| c.sound.as_mut().unwrap().samples[0].bytes = r()),
                "range"
            );
        }
        assert_eq!(refusal(DATA, |c| c.length_us = 0), "length");
        assert_eq!(refusal(DATA, |c| c.length_us = MAX_LENGTH_US + 1), "length");
        assert_eq!(refusal(&vec![0; MAX_INPUT + 1], |_| ()), "length");
        assert_eq!(refusal(DATA, |c| c.video.samples.clear()), "sample count");
        assert_eq!(
            refusal(DATA, |c| c.video.samples[5].at_us = i64::MIN),
            "sample times"
        );
        assert_eq!(
            refusal(DATA, |c| c.video.samples[0].key = false),
            "key frames"
        );
        let many = |c: &mut Clip| {
            let sound = c.sound.as_mut().unwrap();
            sound.samples = vec![sound.samples[0].clone(); MAX_SAMPLES + 1];
        };
        assert_eq!(refusal(DATA, many), "sample count");
        assert_eq!(
            refusal(DATA, |c| c.sound.as_mut().unwrap().rate = 64_000),
            "sound format"
        );
        assert_eq!(
            refusal(DATA, |c| c.sound.as_mut().unwrap().channels = 6),
            "sound format"
        );
    }

    #[test]
    fn frame_rates_are_limited_on_average_and_in_bursts() {
        let rate = |times: &[i64]| {
            let sample = |at_us: &i64| Sample {
                bytes: 0..1,
                at_us: *at_us,
                key: true,
            };
            check_rate(&times.iter().map(sample).collect::<Vec<_>>())
        };
        let steady = |us: i64, count: i64| (0..count).map(|n| n * us).collect::<Vec<_>>();
        assert_eq!(rate(&[5]), Ok(()));
        assert_eq!(rate(&steady(16_666, 600)), Ok(()));
        assert_eq!(rate(&steady(15_000, 600)), Err("frame rate"));
        // Phones vary the distance, but ten frames at one time are a burst.
        let uneven: Vec<_> = (0..600).map(|n| n * 33_333 + n % 3 * 9_000).collect();
        assert_eq!(rate(&uneven), Ok(()));
        let mut burst = steady(33_333, 600);
        burst.extend([700_000; 10]);
        assert_eq!(rate(&burst), Err("frame rate"));
    }

    #[test]
    fn parameter_sets_decide_the_dimensions() {
        assert_eq!(refusal(DATA, |c| c.video.width = 128), "dimensions");
        assert_eq!(
            refusal(DATA, |c| c.video.sequence.clear()),
            "parameter sets"
        );
        assert_eq!(
            refusal(DATA, |c| c.video.sequence = c.video.picture.clone()),
            "parameter sets"
        );
        assert_eq!(
            refusal(DATA, |c| c.video.picture[0].clear()),
            "parameter sets"
        );
        assert_eq!(
            refusal(DATA, |c| c.video.picture[0].resize(MAX_CONFIG + 1, 0)),
            "parameter sets"
        );
        assert_eq!(dimensions(&sequence([40, 23], 4)), Ok((640, 360)));
        assert_eq!(dimensions(&sequence([120, 68], 4)), Ok((1920, 1080)));
        assert_eq!(dimensions(&sequence([68, 120], 0)), Ok((1088, 1920)));
        for (blocks, crop) in [
            ([121, 10], 0),
            ([10, 121], 0),
            ([120, 120], 0),
            ([2, 10], 0),
            ([10, 3], 4),
        ] {
            assert_eq!(dimensions(&sequence(blocks, crop)), Err("dimensions"));
        }
        let mut high = sequence([40, 23], 4);
        for end in 0..high.len() - 1 {
            assert!(dimensions(&high[..end]).is_err());
        }
        high[1] = 110;
        assert_eq!(dimensions(&high), Err("picture format"));
    }

    #[test]
    fn samples_cannot_replace_the_checked_parameter_sets() {
        let unit = |bytes: &[u8]| [&(bytes.len() as u32).to_be_bytes()[..], bytes].concat();
        let known = |set: &[u8]| set == [0x67, 1];
        for ok in [&[0x65, 1][..], &[0x67, 1], &[0x68, 9], &[0x41]] {
            assert_eq!(check_units(&unit(ok).repeat(2), known), Ok(()));
        }
        for bad in [&[0x67, 2][..], &[0x6d, 1], &[0x6f, 1]] {
            let sample = [unit(&[0x65, 1]), unit(bad)].concat();
            assert_eq!(check_units(&sample, known), Err("parameter sets"));
        }
        for bad in [
            &[0, 0, 0, 0][..],
            &[0, 0, 0, 2, 0x65],
            &[0, 0, 0, 1, 0x65, 0],
            &[0xff; 5],
        ] {
            assert_eq!(check_units(bad, known), Err("unit length"));
        }
    }

    #[test]
    fn a_unit_cannot_hide_another_one_behind_a_start_code() {
        let unit = |bytes: &[u8]| [&(bytes.len() as u32).to_be_bytes()[..], bytes].concat();
        for bad in [
            &[0x65, 0, 0, 1, 0x67, 2][..],
            &[0x65, 7, 0, 0, 0, 1],
            &[0x68, 0, 0, 1],
        ] {
            assert_eq!(check_units(&unit(bad), |_| true), Err("start code"));
        }
        // An escaped start code, zeros at the end and a one after the length.
        for ok in [&[0x65, 0, 0, 3, 1][..], &[0x65, 0, 0], &[0x41, 0, 1]] {
            assert_eq!(check_units(&unit(ok).repeat(2), |_| true), Ok(()));
        }
        let hidden = [0, 0, 1, 0x67, 66, 0, 40];
        assert_eq!(
            refusal(DATA, |c| c.video.sequence[0].extend(hidden)),
            "parameter sets"
        );
        assert_eq!(
            refusal(DATA, |c| c.video.picture[0].extend(hidden)),
            "parameter sets"
        );
        let sample = [unit(&[0x67, 1, 2]), unit(&[0x65, 9])].concat();
        let marked = [&START[..], &[0x67, 1, 2], &START, &[0x65, 9]].concat();
        assert_eq!(start_codes(&sample), marked);
        assert!(start_codes(&[]).is_empty());
    }

    #[test]
    fn only_simple_aac_is_accepted() {
        let config = |rate, channels| {
            let samples = Vec::new();
            Sound {
                rate,
                channels,
                samples,
            }
            .config()
        };
        assert_eq!(config(48_000, 2), Some([0x11, 0x90]));
        assert_eq!(config(44_100, 1), Some([0x12, 0x08]));
        assert_eq!(config(22_050, 2), Some([0x13, 0x90]));
        for (rate, channels) in [(48_000, 0), (48_000, 6), (64_000, 2), (8_000, 1)] {
            assert_eq!(config(rate, channels), None);
        }
        assert_eq!(
            [2, 3, 7, 8].map(aac_rate),
            [None, Some(48_000), Some(22_050), None]
        );
    }
}
