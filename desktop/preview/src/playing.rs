//! Playback protocol for one clip per channel. Each `Next` request permits
//! one reply. A seek starts a new generation so the receiver can discard
//! outstanding replies from the previous position.
use super::{MAX_HEIGHT, MAX_INPUT, MAX_WIDTH, bytes, invalid};
use std::collections::VecDeque;
use std::io::{self, Read, Write};

const REQUEST: [u8; 4] = *b"DMC1";
const FORMAT: [u8; 4] = *b"DMC2";
/// Longest part of the clip that one step covers.
pub const STEP_US: u32 = 200_000;
/// Ten minutes.
pub const MAX_LENGTH_US: u32 = 600_000_000;
/// This many frames in a row span at least `BURST_US`, against bursts within the
/// average rate.
pub const BURST: usize = 11;
pub const BURST_US: u32 = 100_000;
const RATES: std::ops::RangeInclusive<u32> = 8_000..=48_000;

const NEXT: u8 = 1;
const SEEK: u8 = 2;

const END: u8 = 0;
const SAME_FRAME: u8 = 1;
const NEW_FRAME: u8 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Order {
    /// Answered with exactly one reply.
    Next { generation: u32 },
    /// Start the next generation at this time in microseconds. Has no reply.
    Seek { generation: u32, to_us: u32 },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Format {
    pub width: u32,
    pub height: u32,
    pub length_us: u32,
    pub sound: Option<Sound>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Sound {
    pub rate: u32,
    pub channels: u8,
}

/// What to present from `at_us` until `until_us`.
#[derive(Clone, PartialEq, Eq)]
pub struct Step {
    pub at_us: u32,
    pub until_us: u32,
    /// Opaque RGBA pixels. Without them the previous frame stays.
    pub frame: Option<Vec<u8>>,
    /// Interleaved samples for exactly this time.
    pub sound: Vec<i16>,
}

/// Reply to `Order::Next`. A missing step signals end of stream.
#[derive(Clone, PartialEq, Eq)]
pub struct Reply {
    pub generation: u32,
    pub step: Option<Step>,
}

pub fn request(mut out: impl Write, clip: &[u8]) -> io::Result<()> {
    if !(1..=MAX_INPUT).contains(&clip.len()) {
        return Err(invalid());
    }
    out.write_all(&REQUEST)?;
    out.write_all(&(clip.len() as u32).to_be_bytes())?;
    out.write_all(clip)?;
    out.flush()
}

/// The orders follow on the same channel.
pub fn read_request(mut source: impl Read) -> io::Result<Vec<u8>> {
    if bytes::<4>(&mut source)? != REQUEST {
        return Err(invalid());
    }
    let len = number(&mut source)? as usize;
    if !(1..=MAX_INPUT).contains(&len) {
        return Err(invalid());
    }
    let mut clip = vec![0; len];
    source.read_exact(&mut clip)?;
    Ok(clip)
}

fn number(source: &mut impl Read) -> io::Result<u32> {
    bytes(source).map(u32::from_be_bytes)
}

impl Order {
    pub fn write(self, mut out: impl Write) -> io::Result<()> {
        let (kind, generation, value) = match self {
            Self::Next { generation } => (NEXT, generation, 0),
            Self::Seek { generation, to_us } => (SEEK, generation, to_us),
        };
        let mut order = [kind; 9];
        order[1..5].copy_from_slice(&generation.to_be_bytes());
        order[5..].copy_from_slice(&value.to_be_bytes());
        out.write_all(&order)
    }

    /// `None` when the app closed the channel between two orders.
    pub fn read(mut source: impl Read) -> io::Result<Option<Self>> {
        let mut kind = [0];
        if source.read(&mut kind)? == 0 {
            return Ok(None);
        }
        let generation = number(&mut source)?;
        match (kind[0], number(&mut source)?) {
            (NEXT, 0) => Ok(Some(Self::Next { generation })),
            (SEEK, to_us) => Ok(Some(Self::Seek { generation, to_us })),
            _ => Err(invalid()),
        }
    }
}

impl Sound {
    /// Number of the audio frame at this time. Both sides use the same formula,
    /// and absolute numbers keep rounding errors from adding up.
    pub fn position(self, at_us: i64) -> i64 {
        (at_us * i64::from(self.rate) + 500_000).div_euclid(1_000_000)
    }

    /// Samples of all channels between two times.
    pub fn samples(self, from_us: i64, until_us: i64) -> usize {
        let frames = self.position(until_us) - self.position(from_us);
        frames.max(0) as usize * usize::from(self.channels)
    }
}

impl Format {
    fn check(self) -> io::Result<Self> {
        let sound = self
            .sound
            .is_none_or(|s| RATES.contains(&s.rate) && matches!(s.channels, 1 | 2));
        let size = (1..=MAX_WIDTH).contains(&self.width) && (1..=MAX_HEIGHT).contains(&self.height);
        if sound && size && (1..=MAX_LENGTH_US).contains(&self.length_us) {
            Ok(self)
        } else {
            Err(invalid())
        }
    }

    pub fn write(self, mut out: impl Write) -> io::Result<()> {
        let sound = self.check()?.sound;
        let sound = sound.unwrap_or(Sound {
            rate: 0,
            channels: 0,
        });
        out.write_all(&FORMAT)?;
        for value in [self.width, self.height, self.length_us, sound.rate] {
            out.write_all(&value.to_be_bytes())?;
        }
        out.write_all(&[sound.channels])?;
        out.flush()
    }

    pub fn read(mut source: impl Read) -> io::Result<Self> {
        if bytes::<4>(&mut source)? != FORMAT {
            return Err(invalid());
        }
        let mut next = || number(&mut source);
        let (width, height, length_us, rate) = (next()?, next()?, next()?, next()?);
        let [channels] = bytes(&mut source)?;
        let sound = (rate != 0 || channels != 0).then_some(Sound { rate, channels });
        Self {
            width,
            height,
            length_us,
            sound,
        }
        .check()
    }

    fn frame_len(self) -> usize {
        (self.width * self.height * 4) as usize
    }

    /// Samples of a step with these times, which must be valid.
    fn sound_len(self, at_us: u32, until_us: u32) -> io::Result<usize> {
        if at_us >= until_us || until_us > self.length_us || until_us - at_us > STEP_US {
            return Err(invalid());
        }
        let samples = |sound: Sound| sound.samples(at_us.into(), until_us.into());
        Ok(self.sound.map_or(0, samples))
    }

    pub fn write_reply(self, mut out: impl Write, reply: &Reply) -> io::Result<()> {
        let (kind, at_us, until_us) = match &reply.step {
            None => (END, self.length_us, self.length_us),
            Some(step) => {
                let len = self.sound_len(step.at_us, step.until_us)?;
                let frame = step.frame.as_ref().map_or(self.frame_len(), Vec::len);
                if step.sound.len() != len || frame != self.frame_len() {
                    return Err(invalid());
                }
                let kind = if step.frame.is_some() {
                    NEW_FRAME
                } else {
                    SAME_FRAME
                };
                (kind, step.at_us, step.until_us)
            }
        };
        out.write_all(&[kind])?;
        for value in [reply.generation, at_us, until_us] {
            out.write_all(&value.to_be_bytes())?;
        }
        if let Some(step) = &reply.step {
            let sound: Vec<_> = step.sound.iter().flat_map(|s| s.to_be_bytes()).collect();
            out.write_all(&sound)?;
            out.write_all(step.frame.as_deref().unwrap_or_default())?;
        }
        out.flush()
    }

    /// A channel closed before the end is an error.
    pub fn read_reply(self, mut source: impl Read) -> io::Result<Reply> {
        let [kind] = bytes(&mut source)?;
        let generation = number(&mut source)?;
        let (at_us, until_us) = (number(&mut source)?, number(&mut source)?);
        if kind == END {
            let valid = at_us == self.length_us && until_us == self.length_us;
            return if valid {
                Ok(Reply {
                    generation,
                    step: None,
                })
            } else {
                Err(invalid())
            };
        }
        if kind != SAME_FRAME && kind != NEW_FRAME {
            return Err(invalid());
        }
        let mut raw = vec![0; self.sound_len(at_us, until_us)? * 2];
        source.read_exact(&mut raw)?;
        let (pairs, _) = raw.as_chunks();
        let sound = pairs.iter().map(|pair| i16::from_be_bytes(*pair)).collect();
        let frame = if kind == NEW_FRAME {
            let mut frame = vec![0; self.frame_len()];
            source.read_exact(&mut frame)?;
            Some(frame)
        } else {
            None
        };
        Ok(Reply {
            generation,
            step: Some(Step {
                at_us,
                until_us,
                frame,
                sound,
            }),
        })
    }
}

/// Orders without a reply, those of earlier generations included.
const MAX_OPEN: usize = 4;
/// Waiting steps and open orders together, with or without a frame.
const MAX_STEPS: usize = 16;
const AHEAD_US: u32 = 250_000;

/// Bound the number of pending requests and buffered steps. Check that
/// each reply continues the timeline for its playback generation.
pub struct Ahead {
    format: Format,
    generation: u32,
    /// Generation of each `Next` without a reply, in the order they were sent.
    open: VecDeque<u32>,
    steps: VecDeque<Step>,
    /// Start times of the last steps, including those that were taken.
    starts: VecDeque<u32>,
    /// End of the newest step, or the latest possible start after a seek.
    reached: u32,
    /// The next step may start before `reached`.
    fresh: bool,
    ended: bool,
    /// Seek that waits for room for an order. A later one replaces it.
    target: Option<u32>,
    /// The last order was a seek.
    sought: bool,
}

impl Ahead {
    pub fn new(format: Format) -> Self {
        Self {
            format,
            generation: 0,
            open: VecDeque::new(),
            steps: VecDeque::new(),
            starts: VecDeque::new(),
            reached: 0,
            fresh: true,
            ended: false,
            target: None,
            sought: false,
        }
    }

    /// Call until it returns `None`, and again after every reply and every step
    /// that was taken.
    pub fn order(&mut self) -> Option<Order> {
        if self.open.len() >= MAX_OPEN {
            return None;
        }
        // A `Next` has room behind a seek and comes before another one, so the
        // open orders also bound the seeks on their way.
        if let Some(to_us) = self.target.filter(|_| !self.sought) {
            self.generation = self.generation.checked_add(1)?;
            (self.target, self.reached, self.fresh) = (None, to_us, true);
            self.starts.clear();
            self.sought = true;
            return Some(Order::Seek {
                generation: self.generation,
                to_us,
            });
        }
        let buffered = self.steps.front().map_or(0, |s| self.reached - s.at_us);
        if self.ended || self.steps.len() + self.open.len() >= MAX_STEPS || buffered >= AHEAD_US {
            return None;
        }
        self.open.push_back(self.generation);
        self.sought = false;
        Some(Order::Next {
            generation: self.generation,
        })
    }

    /// Drop everything buffered. `order` sends the seek.
    pub fn seek(&mut self, to_us: u32) {
        self.target = Some(to_us.min(self.format.length_us));
        self.steps.clear();
        self.ended = false;
    }

    /// The channel keeps the order, so each reply belongs to the oldest open
    /// `Next` and has to carry its generation.
    pub fn reply(&mut self, reply: Reply) -> io::Result<()> {
        if self.open.pop_front() != Some(reply.generation) {
            return Err(invalid());
        }
        if reply.generation < self.generation || self.target.is_some() {
            return Ok(());
        }
        let Some(step) = reply.step else {
            self.ended = !self.fresh && self.reached == self.format.length_us;
            return if self.ended { Ok(()) } else { Err(invalid()) };
        };
        // Every position starts with a frame, at or before the target.
        let follows = if self.fresh {
            step.at_us <= self.reached && step.frame.is_some()
        } else {
            step.at_us == self.reached
        };
        if self.ended || !follows {
            return Err(invalid());
        }
        // Only a step of full length precedes one without a frame. So the limit
        // for frames also holds for all steps, except for one at the start.
        if self.starts.len() == BURST {
            let first = self.starts.pop_front().unwrap_or_default();
            if step.at_us - first < BURST_US {
                return Err(invalid());
            }
        }
        self.starts.push_back(step.at_us);
        (self.reached, self.fresh) = (step.until_us, false);
        self.steps.push_back(step);
        Ok(())
    }

    /// The helper owes a reply. The caller limits how long it waits for one.
    pub fn waits(&self) -> bool {
        !self.open.is_empty()
    }

    /// Next step in order, without removing it.
    pub fn peek(&self) -> Option<&Step> {
        self.steps.front()
    }

    /// Newest buffered step. Its sound can be queued before `peek` is due.
    pub fn latest(&self) -> Option<&Step> {
        self.steps.back()
    }

    pub fn take(&mut self) -> Option<Step> {
        self.steps.pop_front()
    }

    /// All steps were taken and none follow.
    pub fn finished(&self) -> bool {
        self.ended && self.steps.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIP: Format = Format {
        width: 2,
        height: 1,
        length_us: 1_000_000,
        sound: Some(Sound {
            rate: 8_000,
            channels: 2,
        }),
    };

    fn step(at_us: u32, until_us: u32, frame: bool) -> Step {
        let sound = CLIP.sound.unwrap().samples(at_us.into(), until_us.into());
        Step {
            at_us,
            until_us,
            frame: frame.then(|| vec![9; 8]),
            sound: vec![-2; sound],
        }
    }

    fn reply(generation: u32, step: Option<Step>) -> Reply {
        Reply { generation, step }
    }

    #[test]
    fn messages_survive_the_channel_and_reject_every_truncation() {
        let mut data = vec![];
        request(&mut data, &[1, 2, 3]).unwrap();
        let requested = data.len();
        let orders = [
            Order::Next { generation: 3 },
            Order::Seek {
                generation: 4,
                to_us: 700,
            },
        ];
        for order in orders {
            order.write(&mut data).unwrap();
        }
        let mut source = data.as_slice();
        assert_eq!(read_request(&mut source).unwrap(), [1, 2, 3]);
        for order in orders {
            assert_eq!(Order::read(&mut source).unwrap(), Some(order));
        }
        assert_eq!(Order::read(&mut source).unwrap(), None);
        for end in 0..requested {
            assert!(read_request(&data[..end]).is_err());
        }
        for end in 1..9 {
            assert!(Order::read(&data[requested..][..end]).is_err());
        }

        for format in [
            CLIP,
            Format {
                sound: None,
                ..CLIP
            },
        ] {
            let mut head = vec![];
            format.write(&mut head).unwrap();
            assert_eq!(Format::read(head.as_slice()).unwrap(), format);
            assert!((0..head.len()).all(|end| Format::read(&head[..end]).is_err()));
        }
        for sent in [
            reply(1, Some(step(5, 40_000, true))),
            reply(2, Some(step(799_999, 999_999, false))),
            reply(3, Some(step(0, 1, true))),
            reply(4, None),
        ] {
            let mut data = vec![];
            CLIP.write_reply(&mut data, &sent).unwrap();
            assert!(CLIP.read_reply(data.as_slice()).unwrap() == sent);
            assert!((0..data.len()).all(|end| CLIP.read_reply(&data[..end]).is_err()));
        }
    }

    #[test]
    fn formats_and_steps_outside_the_limits_are_refused() {
        let sound = |rate, channels| Some(Sound { rate, channels });
        for format in [
            Format { width: 0, ..CLIP },
            Format {
                width: MAX_WIDTH + 1,
                ..CLIP
            },
            Format {
                height: MAX_HEIGHT + 1,
                ..CLIP
            },
            Format {
                length_us: 0,
                ..CLIP
            },
            Format {
                length_us: MAX_LENGTH_US + 1,
                ..CLIP
            },
            Format {
                sound: sound(8_000, 3),
                ..CLIP
            },
            Format {
                sound: sound(0, 1),
                ..CLIP
            },
            Format {
                sound: sound(48_001, 1),
                ..CLIP
            },
        ] {
            assert!(format.write(io::sink()).is_err(), "{format:?}");
        }
        let mut short = step(0, 100, true);
        short.sound.pop();
        let small = Step {
            frame: Some(vec![0; 4]),
            ..step(0, 100, false)
        };
        for wrong in [short, small] {
            assert!(
                CLIP.write_reply(io::sink(), &reply(0, Some(wrong)))
                    .is_err()
            );
        }
        // Wrong times must fail before anything is allocated for them.
        for (kind, at_us, until_us) in [
            (SAME_FRAME, 5, 5),
            (SAME_FRAME, 6, 5),
            (SAME_FRAME, 0, STEP_US + 1),
            (NEW_FRAME, 900_000, 1_000_001),
            (NEW_FRAME, 0, u32::MAX),
            (END, 0, 0),
            (END, 1_000_000, 1_000_001),
            (3, 0, 1),
        ] {
            let mut data = vec![kind, 0, 0, 0, 0];
            data.extend([at_us, until_us].map(u32::to_be_bytes).concat());
            data.resize(100_000, 0);
            assert!(
                CLIP.read_reply(data.as_slice()).is_err(),
                "{kind} {at_us} {until_us}"
            );
        }
        assert!(Order::read([NEXT, 0, 0, 0, 1, 0, 0, 0, 1].as_slice()).is_err());
        assert!(Order::read([3; 9].as_slice()).is_err());
        assert!(request(io::sink(), &[]).is_err());
        assert!(request(io::sink(), &vec![0; MAX_INPUT + 1]).is_err());
    }

    /// Orders sent now. Panics when there is no limit.
    fn orders(ahead: &mut Ahead) -> usize {
        (0..100).take_while(|_| ahead.order().is_some()).count()
    }

    #[test]
    fn credit_is_bounded_by_orders_frames_and_time() {
        let mut ahead = Ahead::new(CLIP);
        assert_eq!(orders(&mut ahead), MAX_OPEN);
        // The longest steps: the buffer passes 250 ms with two of them.
        for n in 0..4 {
            ahead
                .reply(reply(0, Some(step(n * STEP_US, (n + 1) * STEP_US, true))))
                .unwrap();
            assert_eq!(orders(&mut ahead), usize::from(n == 0));
            assert_eq!(ahead.latest().unwrap().at_us, n * STEP_US);
        }
        assert_eq!(ahead.peek().unwrap().at_us, 0);
        // Short steps, with frames or only with sound: their number is the limit.
        for frames in [true, false] {
            let mut ahead = Ahead::new(CLIP);
            let mut at = 0;
            while orders(&mut ahead) > 0 || ahead.waits() {
                let next = step(at, at + 10_000, frames || at == 0);
                ahead.reply(reply(0, Some(next))).unwrap();
                at += 10_000;
                assert!(ahead.steps.len() + ahead.open.len() <= MAX_STEPS);
            }
            assert_eq!(ahead.steps.len(), MAX_STEPS);
            ahead.take().unwrap();
            assert_eq!(orders(&mut ahead), 1);
        }
    }

    #[test]
    fn steps_cannot_be_shorter_than_the_frame_rate_allows() {
        for (length, frames) in [(1, false), (1, true), (9_000, false)] {
            let mut ahead = Ahead::new(CLIP);
            let mut accepted = 0;
            // Taken at once, so the queue stays empty.
            while accepted < 100 && ahead.order().is_some() {
                let at = accepted * length;
                let next = step(at, at + length, frames || at == 0);
                if ahead.reply(reply(0, Some(next))).is_err() {
                    break;
                }
                ahead.take().unwrap();
                accepted += 1;
            }
            assert_eq!(accepted, BURST as u32, "{length} {frames}");
        }
    }

    #[test]
    fn each_order_has_one_reply_of_its_generation() {
        let waiting = || {
            let mut ahead = Ahead::new(CLIP);
            assert_eq!(orders(&mut ahead), MAX_OPEN);
            ahead.reply(reply(0, Some(step(0, 40_000, true)))).unwrap();
            ahead.seek(500_000);
            // Three orders of generation 0, then the seek and one of generation 1.
            assert_eq!(orders(&mut ahead), 2);
            ahead
        };
        let new = || reply(1, Some(step(500_000, 540_000, true)));
        assert!(waiting().reply(new()).is_err(), "before the older replies");
        let mut ahead = waiting();
        for _ in 0..3 {
            ahead.reply(reply(0, None)).unwrap();
        }
        assert!(ahead.reply(reply(0, None)).is_err(), "a fourth old reply");
        let mut ahead = waiting();
        for _ in 0..3 {
            ahead.reply(reply(0, None)).unwrap();
        }
        ahead.reply(new()).unwrap();
        assert!(!ahead.waits());
        assert!(ahead.reply(new()).is_err(), "a second reply to one order");
    }

    #[test]
    fn late_replies_after_a_seek_are_dropped_with_the_end() {
        let mut ahead = Ahead::new(CLIP);
        ahead.seek(900_000);
        assert_eq!(
            ahead.order(),
            Some(Order::Seek {
                generation: 1,
                to_us: 900_000
            })
        );
        assert_eq!(orders(&mut ahead), MAX_OPEN);
        ahead
            .reply(reply(1, Some(step(890_000, 1_000_000, true))))
            .unwrap();
        // The end is on its way three times when the user seeks.
        ahead.seek(100_000);
        assert!(ahead.peek().is_none() && ahead.latest().is_none());
        ahead.reply(reply(1, None)).unwrap();
        assert!(!ahead.finished(), "before the seek was sent");
        assert_eq!(
            ahead.order(),
            Some(Order::Seek {
                generation: 2,
                to_us: 100_000
            })
        );
        assert_eq!(orders(&mut ahead), 2, "late replies still count as open");
        assert!(ahead.waits());
        for _ in 0..2 {
            ahead.reply(reply(1, None)).unwrap();
            assert!(!ahead.finished(), "after the seek was sent");
        }
        ahead
            .reply(reply(2, Some(step(90_000, 120_000, true))))
            .unwrap();
        assert_eq!(ahead.take().unwrap().at_us, 90_000);
    }

    #[test]
    fn the_clip_is_finished_after_its_last_step_was_taken() {
        let mut ahead = Ahead::new(CLIP);
        ahead.seek(u32::MAX);
        assert_eq!(
            ahead.order(),
            Some(Order::Seek {
                generation: 1,
                to_us: 1_000_000
            })
        );
        assert_eq!(orders(&mut ahead), MAX_OPEN);
        ahead
            .reply(reply(1, Some(step(960_000, 1_000_000, true))))
            .unwrap();
        for _ in 0..3 {
            ahead.reply(reply(1, None)).unwrap();
        }
        assert!(!ahead.finished() && !ahead.waits() && ahead.order().is_none());
        ahead.take().unwrap();
        assert!(ahead.finished());
        ahead.seek(0);
        assert!(!ahead.finished() && ahead.order().is_some());
    }

    #[test]
    fn repeated_seeks_wait_for_room_and_become_one() {
        let mut ahead = Ahead::new(CLIP);
        assert_eq!(orders(&mut ahead), MAX_OPEN);
        for to in 0..1_000 {
            ahead.seek(to);
            assert_eq!(ahead.order(), None);
        }
        ahead.reply(reply(0, Some(step(0, 40_000, true)))).unwrap();
        assert_eq!(
            ahead.order(),
            Some(Order::Seek {
                generation: 1,
                to_us: 999
            })
        );
        // Even if the caller seeks after every order.
        ahead.seek(5);
        assert_eq!(ahead.order(), Some(Order::Next { generation: 1 }));
        assert_eq!(ahead.order(), None);
    }

    #[test]
    fn replies_that_do_not_continue_the_clip_are_refused() {
        let first = || reply(0, Some(step(0, 40_000, true)));
        let started = || {
            let mut ahead = Ahead::new(CLIP);
            assert_eq!(orders(&mut ahead), MAX_OPEN);
            ahead.reply(first()).unwrap();
            ahead
        };
        for wrong in [
            reply(0, Some(step(0, 40_000, true))),
            reply(0, Some(step(40_001, 60_000, true))),
            reply(1, Some(step(40_000, 60_000, true))),
            reply(0, None),
            reply(1, None),
        ] {
            assert!(started().reply(wrong).is_err());
        }
        let mut ahead = Ahead::new(CLIP);
        assert!(ahead.reply(first()).is_err(), "nothing was ordered");
        ahead.order().unwrap();
        assert!(
            ahead.reply(reply(0, Some(step(1, 9, true)))).is_err(),
            "starts late"
        );
        let mut ahead = Ahead::new(CLIP);
        ahead.order().unwrap();
        assert!(
            ahead.reply(reply(0, Some(step(0, 9, false)))).is_err(),
            "no frame"
        );
        let mut ahead = Ahead::new(CLIP);
        ahead.generation = u32::MAX;
        ahead.seek(0);
        assert!(ahead.order().is_none(), "generations never repeat");
    }
}
