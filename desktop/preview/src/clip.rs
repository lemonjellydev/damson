//! Decode one clip in memory. Each `Next` request advances the presentation
//! timeline by at most `STEP_US` and returns at most one video frame.
use crate::samples::{self, Clip};
use crate::{container, system};
use damson_preview::playing::{self, Format, Order, Reply, STEP_US, Step};
use damson_preview::{MAX_HEIGHT, MAX_WIDTH};
use image::{RgbaImage, imageops};
use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read, Write};

/// One frame ready for display plus up to 16 reordered H.264 frames.
const MAX_WAITING: usize = 17;
/// Bound the work to decode from a key frame to the requested seek position.
const MAX_SEEK: usize = 300;

pub struct Player<'a> {
    data: &'a [u8],
    clip: Clip,
    video: system::Video,
    sound: Option<Track>,
    /// Size before rotation.
    size: (u32, u32),
    /// Times of the presented frames, ascending.
    times: Vec<i64>,
    shown: usize,
    /// Next sample in decoding order.
    sample: usize,
    /// Frames buffered in presentation order.
    waiting: BTreeMap<i64, Vec<u8>>,
    now: i64,
}

/// Charge initialization and each order against the processing deadline.
/// Time spent waiting for the next order includes pauses in playback.
pub fn serve(mut channel: impl Read, mut out: impl Write, busy: impl Fn(bool)) -> io::Result<()> {
    busy(true);
    let data = playing::read_request(&mut channel)?;
    let mut player = Player::read(&data).ok_or(ErrorKind::InvalidData)?;
    let format = player.format();
    format.write(&mut out)?;
    busy(false);
    let mut current = 0;
    while let Some(order) = Order::read(&mut channel)? {
        busy(true);
        match order {
            Order::Next { generation } if generation == current => {
                let step = player.step()?;
                format.write_reply(&mut out, &Reply { generation, step })?;
            }
            Order::Seek { generation, to_us } if generation.checked_sub(1) == Some(current) => {
                current = generation;
                player.seek(to_us.into()).ok_or(ErrorKind::InvalidData)?;
            }
            _ => return Err(ErrorKind::InvalidData.into()),
        }
        busy(false);
    }
    Ok(())
}

impl<'a> Player<'a> {
    fn read(data: &'a [u8]) -> Option<Self> {
        Self::open(data, container::read(data).ok()?, (MAX_WIDTH, MAX_HEIGHT))
    }

    fn open(data: &'a [u8], clip: Clip, limit: (u32, u32)) -> Option<Self> {
        clip.check(data).ok()?;
        let video = &clip.video;
        let limit = if turned(video.turn) {
            (limit.1, limit.0)
        } else {
            limit
        };
        let size = fit((video.width.into(), video.height.into()), limit);
        let shown = 0..clip.length_us;
        let mut times: Vec<_> = video.samples.iter().map(|s| s.at_us).collect();
        times.retain(|at| shown.contains(at));
        times.sort_unstable();
        times.dedup();
        times.first()?;
        let sound = match &clip.sound {
            Some(sound) => Some(Track::open(sound)?),
            None => None,
        };
        let video = system::Video::open(video, size)?;
        Some(Self {
            data,
            clip,
            video,
            sound,
            size,
            times,
            shown: 0,
            sample: 0,
            waiting: BTreeMap::new(),
            now: 0,
        })
    }

    /// Size of the frames.
    pub fn size(&self) -> (u32, u32) {
        let (width, height) = self.size;
        if turned(self.clip.video.turn) {
            (height, width)
        } else {
            (width, height)
        }
    }

    pub fn format(&self) -> Format {
        let (width, height) = self.size();
        let sound = self.clip.sound.as_ref();
        Format {
            width,
            height,
            length_us: self.clip.length_us as u32,
            sound: sound.map(|s| playing::Sound {
                rate: s.rate,
                channels: s.channels,
            }),
        }
    }

    /// Continue at the frame that is visible at this time.
    pub fn seek(&mut self, to_us: i64) -> Option<()> {
        let to = to_us.clamp(0, self.clip.length_us);
        self.shown = self.times.partition_point(|at| *at <= to).saturating_sub(1);
        // Later samples can depend on the key frame, but not on earlier ones.
        let samples = &self.clip.video.samples;
        let target = self.times[self.shown];
        let before = |s: &samples::Sample| s.key && s.at_us <= target;
        self.sample = samples.iter().rposition(before).unwrap_or(0);
        let distance = samples[self.sample..]
            .iter()
            .position(|s| s.at_us == target);
        if distance.is_none_or(|samples| samples > MAX_SEEK) {
            let key = samples[self.sample].at_us;
            let last = self.times.len() - 1;
            self.shown = self.times.partition_point(|at| *at < key).min(last);
        }
        self.now = self.times[self.shown].min(to);
        self.waiting.clear();
        self.video.reset()?;
        match (&mut self.sound, &self.clip.sound) {
            (Some(track), Some(sound)) => track.seek(sound, self.now),
            _ => Some(()),
        }
    }

    /// `Ok(None)` at the end of the clip.
    pub fn step(&mut self) -> io::Result<Option<Step>> {
        let at_us = self.now;
        if at_us >= self.clip.length_us {
            return Ok(None);
        }
        let frame = match self.times.get(self.shown) {
            // The first frame also covers the time before it.
            Some(due) if *due <= at_us || self.shown == 0 => {
                let due = *due;
                self.shown += 1;
                Some(self.frame(due).ok_or(ErrorKind::InvalidData)?)
            }
            _ => None,
        };
        let next = self.times.get(self.shown).copied().unwrap_or(i64::MAX);
        let end = next
            .min(at_us + i64::from(STEP_US))
            .min(self.clip.length_us);
        let sound = match (&mut self.sound, &self.clip.sound) {
            (Some(track), Some(sound)) => track.between(self.data, sound, at_us, end),
            _ => Some(Vec::new()),
        };
        self.now = end;
        Ok(Some(Step {
            at_us: at_us as u32,
            until_us: end as u32,
            frame,
            sound: sound.ok_or(ErrorKind::InvalidData)?,
        }))
    }

    fn frame(&mut self, due: i64) -> Option<Vec<u8>> {
        // Other frames only serve as references, before a seek target or after
        // the end that an edit has set.
        let wanted = due..self.clip.length_us;
        while !self.waiting.contains_key(&due) {
            let (time, pixels) = self.video.next(&wanted, || {
                let sample = self.clip.video.samples.get(self.sample)?;
                self.sample += 1;
                Some((&self.data[sample.bytes.clone()], sample.at_us))
            })?;
            self.waiting.insert(time, pixels);
            if self.waiting.len() > MAX_WAITING {
                return None;
            }
        }
        let pixels = self.waiting.remove(&due)?;
        let image = RgbaImage::from_raw(self.size.0, self.size.1, pixels)?;
        let image = match self.clip.video.turn {
            samples::Turn::None => image,
            samples::Turn::Quarter => imageops::rotate90(&image),
            samples::Turn::Half => imageops::rotate180(&image),
            samples::Turn::ThreeQuarters => imageops::rotate270(&image),
        };
        Some(image.into_raw())
    }
}

fn turned(turn: samples::Turn) -> bool {
    matches!(turn, samples::Turn::Quarter | samples::Turn::ThreeQuarters)
}

/// Largest size with the same shape. Small clips keep their size.
fn fit((width, height): (u32, u32), (max_width, max_height): (u32, u32)) -> (u32, u32) {
    if width <= max_width && height <= max_height {
        (width, height)
    } else if width * max_height > height * max_width {
        (max_width, (height * max_width / width).max(1))
    } else {
        ((width * max_height / height).max(1), max_height)
    }
}

struct Track {
    decoder: system::Sound,
    format: playing::Sound,
    next: usize,
    /// Position and frames of the packet decoded last.
    start: i64,
    block: Vec<i16>,
}

impl Track {
    fn open(sound: &samples::Sound) -> Option<Self> {
        Some(Self {
            decoder: system::Sound::open(sound)?,
            format: playing::Sound {
                rate: sound.rate,
                channels: sound.channels,
            },
            next: 0,
            start: 0,
            block: Vec::new(),
        })
    }

    fn seek(&mut self, sound: &samples::Sound, to_us: i64) -> Option<()> {
        // A packet overlaps the one before it.
        let current = sound.samples.partition_point(|s| s.at_us <= to_us);
        self.next = current.saturating_sub(2);
        self.block.clear();
        self.decoder.reset()
    }

    /// Frames of this section, silent where the track has none.
    fn between(
        &mut self,
        data: &[u8],
        sound: &samples::Sound,
        from: i64,
        to: i64,
    ) -> Option<Vec<i16>> {
        let channels = usize::from(self.format.channels);
        let mut out = vec![0; self.format.samples(from, to)];
        let (from, to) = (self.format.position(from), self.format.position(to));
        loop {
            let end = self.start + (self.block.len() / channels) as i64;
            let (first, last) = (self.start.max(from), end.min(to));
            if first < last {
                let place = |at: i64, base: i64| (at - base) as usize * channels;
                let part = &self.block[place(first, self.start)..place(last, self.start)];
                out[place(first, from)..place(last, from)].copy_from_slice(part);
            }
            let Some(packet) = sound.samples.get(self.next).filter(|_| end < to) else {
                return Some(out);
            };
            self.next += 1;
            let first = self.format.position(packet.at_us);
            let packet = &data[packet.bytes.clone()];
            (self.start, self.block) = self.decoder.decode(packet, first)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use damson_preview::playing::Ahead;

    /// Generated pattern, 64 by 48 pixels, 20 frames in two thirds of a second
    /// and a 440 Hz tone. A red box moves right by 4 pixels per frame.
    const CLIP: &[u8] = include_bytes!("../tests/clip.mp4");
    const LENGTH: u32 = 666_666;

    fn player() -> Player<'static> {
        Player::read(CLIP).unwrap()
    }

    fn steps(player: &mut Player) -> Vec<Step> {
        std::iter::from_fn(|| player.step().unwrap()).collect()
    }

    fn first(data: &[u8]) -> Option<Vec<u8>> {
        Player::read(data)?.step().ok()??.frame
    }

    /// First red column in the middle row.
    fn red(frame: &[u8]) -> Option<usize> {
        let row = &frame[24 * 64 * 4..][..64 * 4];
        row.chunks(4)
            .position(|p| p[0] > 150 && p[1] < 90 && p[2] < 90)
    }

    #[test]
    fn frames_and_sound_follow_one_time_line() {
        let mut player = player();
        let sound = Some(playing::Sound {
            rate: 48_000,
            channels: 2,
        });
        let format = Format {
            width: 64,
            height: 48,
            length_us: LENGTH,
            sound,
        };
        assert_eq!(player.format(), format);
        let steps = steps(&mut player);
        let times: Vec<_> = steps.iter().map(|s| s.at_us).collect();
        assert_eq!(
            times,
            (0..20).map(|n| n * 1_000_000 / 30).collect::<Vec<_>>()
        );
        for (n, step) in steps.iter().enumerate().take(14) {
            let left = red(step.frame.as_ref().unwrap()).unwrap();
            assert!(left.abs_diff(n * 4 + 1) <= 3, "frame {n} starts at {left}");
        }
        // Every step continues exactly where the sound before it ended.
        let sound: Vec<_> = steps
            .iter()
            .flat_map(|s| s.sound.chunks(2))
            .map(|f| f[0])
            .collect();
        assert_eq!(sound.len(), 32_000);
        let waves = sound.windows(2).filter(|w| w[0] <= 0 && w[1] > 0).count();
        assert!((290..=296).contains(&waves), "{waves}");
    }

    #[test]
    fn seeking_shows_the_frame_of_that_time() {
        let all = steps(&mut player());
        let mut player = player();
        for (to, index) in [
            (400_000, 12),
            (0, 0),
            (650_000, 19),
            (i64::from(LENGTH) * 2, 19),
            (-1, 0),
        ] {
            player.seek(to).unwrap();
            let step = player.step().unwrap().unwrap();
            assert_eq!(step.at_us, all[index].at_us);
            assert!(step.frame == all[index].frame, "seek to {to}");
            assert_eq!(step.sound.len(), all[index].sound.len());
        }
    }

    #[test]
    fn long_gaps_are_divided_and_sizes_keep_their_shape() {
        let mut player = player();
        player.times.truncate(1);
        let steps = steps(&mut player);
        let times: Vec<_> = steps.iter().map(|s| (s.at_us, s.frame.is_some())).collect();
        let later = [(200_000, false), (400_000, false), (600_000, false)];
        assert_eq!((times[0], &times[1..]), ((0, true), &later[..]));
        assert_eq!(steps.iter().map(|s| s.sound.len()).sum::<usize>(), 64_000);
        for (from, to) in [
            ((64, 48), (64, 48)),
            ((1920, 1080), (640, 360)),
            ((1080, 1920), (270, 480)),
            ((1920, 16), (640, 5)),
            ((16, 1920), (4, 480)),
            ((641, 1), (640, 1)),
        ] {
            assert_eq!(fit(from, (640, 480)), to);
        }
    }

    #[test]
    fn damaged_samples_stop_the_clip() {
        let clip = container::read(CLIP).unwrap();
        let mut data = CLIP.to_vec();
        // Keep the length of the unit so that only the decoder can object. It
        // can read 16 samples ahead before it returns the first frame.
        let units = clip.video.samples.iter();
        let mut units = units.map(|s| s.bytes.start + 5..s.bytes.end);
        let key = units.next().unwrap();
        units.skip(16).for_each(|unit| data[unit].fill(0xff));
        let mut player = Player::open(&data, clip, (640, 480)).unwrap();
        assert!(player.step().unwrap().unwrap().frame.is_some());
        assert!(std::iter::from_fn(|| player.step().transpose()).any(|step| step.is_err()));
        assert!(first(&data).is_some());
        data[key].fill(0xff);
        assert!(first(&data).is_none());
    }

    #[test]
    fn rotation_and_scaling_apply_to_the_whole_clip() {
        let plain = first(CLIP).unwrap();
        for (turn, size, corner) in [
            // Where the top left corner of the stored picture ends up.
            (samples::Turn::Quarter, (48, 64), 47),
            (samples::Turn::Half, (64, 48), 64 * 48 - 1),
            (samples::Turn::ThreeQuarters, (48, 64), 48 * 63),
        ] {
            let mut clip = container::read(CLIP).unwrap();
            clip.video.turn = turn;
            let mut player = Player::open(CLIP, clip, (640, 480)).unwrap();
            assert_eq!(player.size(), size);
            let frame = player.step().unwrap().unwrap().frame.unwrap();
            assert_eq!(frame[corner * 4..][..4], plain[..4]);
        }
        let clip = container::read(CLIP).unwrap();
        let mut player = Player::open(CLIP, clip, (32, 32)).unwrap();
        assert_eq!(player.size(), (32, 24));
        let frame = player.step().unwrap().unwrap().frame.unwrap();
        assert_eq!(frame.len(), 32 * 24 * 4);
    }

    #[test]
    fn the_app_decides_how_far_a_clip_is_decoded() {
        let next = |generation| Order::Next { generation };
        let seek = |generation, to_us| Order::Seek { generation, to_us };
        let played = |orders: &[Order]| {
            let (mut input, mut out) = (vec![], vec![]);
            playing::request(&mut input, CLIP).unwrap();
            for order in orders {
                order.write(&mut input).unwrap();
            }
            serve(input.as_slice(), &mut out, |_| ()).map(|()| out)
        };
        let out = played(&[
            next(0),
            seek(1, 400_000),
            next(1),
            next(1),
            seek(2, u32::MAX),
            next(2),
            next(2),
            next(2),
        ]);
        let out = out.unwrap();
        let mut source = out.as_slice();
        let format = Format::read(&mut source).unwrap();
        let mut replies = vec![];
        while !source.is_empty() {
            let reply = format.read_reply(&mut source).unwrap();
            replies.push((reply.generation, reply.step.map(|s| (s.at_us, s.until_us))));
        }
        let expected = [
            (0, Some((0, 33_333))),
            (1, Some((400_000, 433_333))),
            (1, Some((433_333, 466_666))),
            (2, Some((633_333, LENGTH))),
            (2, None),
            (2, None),
        ];
        assert_eq!(replies, expected);
        for wrong in [next(1), seek(0, 0), seek(2, 0)] {
            assert!(played(&[wrong]).is_err());
        }
        assert!(serve(&b"DMC1"[..], io::sink(), |_| ()).is_err());
    }

    #[test]
    fn the_credit_rules_play_a_whole_clip() {
        let (input, mut app) = io::pipe().unwrap();
        let (mut replies, output) = io::pipe().unwrap();
        let service = std::thread::spawn(move || serve(input, output, |_| ()));
        playing::request(&mut app, CLIP).unwrap();
        let format = Format::read(&mut replies).unwrap();
        let mut ahead = Ahead::new(format);
        let (mut at, mut sound, mut sought) = (0, 0, false);
        while !ahead.finished() {
            while let Some(order) = ahead.order() {
                order.write(&mut app).unwrap();
            }
            if ahead.peek().is_none() {
                let reply = format.read_reply(&mut replies).unwrap();
                ahead.reply(reply).unwrap();
                continue;
            }
            let step = ahead.take().unwrap();
            if at == 300_000 && !sought {
                // Several orders are open here.
                ahead.seek(100_000);
                (at, sound, sought) = (100_000, 0, true);
                continue;
            }
            assert_eq!(step.at_us, at);
            at = step.until_us;
            sound += step.sound.len();
        }
        assert!(sought);
        assert_eq!((at, sound), (LENGTH, (32_000 - 4_800) * 2));
        drop((app, replies));
        // Replies to the last open orders meet a closed channel.
        let _ = service.join().unwrap();
    }

    #[test]
    fn every_position_starts_with_a_frame() {
        let mut clip = container::read(CLIP).unwrap();
        clip.length_us += 5_000_000;
        for sample in &mut clip.video.samples {
            sample.at_us += 5_000_000;
        }
        let mut player = Player::open(CLIP, clip, (640, 480)).unwrap();
        for to in [None, Some(0), Some(300_000), Some(5_100_000)] {
            if let Some(to) = to {
                player.seek(to).unwrap();
            }
            let step = player.step().unwrap().unwrap();
            assert!(step.frame.is_some(), "{to:?}");
            assert!(player.step().unwrap().unwrap().at_us == step.until_us);
        }
    }

    #[test]
    fn a_distant_seek_continues_at_the_key_frame() {
        let mut clip = container::read(CLIP).unwrap();
        // The only key frame is 700 samples before the last frame.
        let last = clip.video.samples[19].clone();
        clip.length_us = 40_000_000;
        for n in 0..700 {
            clip.video.samples.push(samples::Sample {
                at_us: 700_000 + n * 33_000,
                ..last.clone()
            });
        }
        let mut player = Player::open(CLIP, clip, (640, 480)).unwrap();
        player.seek(8_000_000).unwrap();
        assert!(player.now > 7_900_000, "within reach");
        player.seek(40_000_000).unwrap();
        assert_eq!((player.now, player.sample), (0, 0));
    }
}
