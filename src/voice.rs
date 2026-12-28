//! Control and 20 ms mono blocks on a live, authenticated call.
pub mod screen;
use screen::{Screen, View};
use std::io;
pub const SAMPLES: usize = 320;
pub type Samples = Box<[i16; SAMPLES]>;
const SIGNAL: u8 = 12;
const AUDIO: u8 = 13;
const TIMED_VOICE: u8 = 15;
const TIMED_SOUND: u8 = 16;
const TIMED_PULSE: u8 = 17;
const PULSE_SIZE: usize = 8 + 8 + 1;
const SIZE: usize = 4 + 2 * SAMPLES;
const VOICE_SIZE: usize = 8 + SIZE;
const SOUND_SIZE: usize = 8 + 8 + 2 * SAMPLES;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Track {
    Voice(u32),
    Screen(View),
}

#[derive(PartialEq, Eq)]
pub enum Packet {
    Ring,
    Answer,
    Start,
    End,
    Ended,
    NoAnswer,
    Pulse,
    TimedPulse {
        elapsed_ms: u64,
        /// Newest time received from the other endpoint. Zero before the
        /// first packet.
        heard_ms: u64,
        pause: bool,
        paused: bool,
    },
    Screen(Screen),
    Audio {
        sequence: u32,
        samples: Samples,
    },
    /// Milliseconds at send time since this endpoint sent `Answer` or `Start`.
    Timed {
        elapsed_ms: u64,
        track: Track,
        samples: Samples,
    },
}

pub(crate) fn valid(kind: u8, size: usize) -> bool {
    matches!(
        (kind, size),
        (SIGNAL, 1)
            | (AUDIO, SIZE)
            | (TIMED_VOICE, VOICE_SIZE)
            | (TIMED_SOUND, SOUND_SIZE)
            | (TIMED_PULSE, PULSE_SIZE)
    ) || (kind == screen::KIND && screen::valid_size(size))
}
pub(crate) fn decode(kind: u8, payload: &[u8]) -> io::Result<Packet> {
    if !valid(kind, payload.len()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    use Packet::*;
    if kind == screen::KIND {
        return screen::Screen::decode(payload).map(Screen);
    }
    if kind == TIMED_PULSE {
        if payload[16] > 3 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        return Ok(TimedPulse {
            elapsed_ms: u64::from_be_bytes(payload[..8].try_into().unwrap()),
            heard_ms: u64::from_be_bytes(payload[8..16].try_into().unwrap()),
            pause: payload[16] & 1 != 0,
            paused: payload[16] & 2 != 0,
        });
    }
    if kind == SIGNAL {
        return match payload[0] {
            0 => Ok(Ring),
            1 => Ok(Answer),
            2 => Ok(Start),
            3 => Ok(End),
            4 => Ok(Ended),
            5 => Ok(NoAnswer),
            6 => Ok(Pulse),
            _ => Err(io::ErrorKind::InvalidData.into()),
        };
    }
    let (header, audio) = payload.split_at(payload.len() - 2 * SAMPLES);
    let mut samples = Box::new([0; SAMPLES]);
    for (sample, bytes) in samples.iter_mut().zip(audio.as_chunks::<2>().0) {
        *sample = i16::from_le_bytes(*bytes);
    }
    if kind == AUDIO {
        let sequence = u32::from_be_bytes(header.try_into().unwrap());
        return Ok(Audio { sequence, samples });
    }
    let elapsed_ms = u64::from_be_bytes(header[..8].try_into().unwrap());
    let id = u32::from_be_bytes(header[8..12].try_into().unwrap());
    let track = if kind == TIMED_VOICE {
        Track::Voice(id)
    } else {
        let watch = u32::from_be_bytes(header[12..].try_into().unwrap());
        if id == 0 || watch == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Track::Screen(View { share: id, watch })
    };
    Ok(Timed {
        elapsed_ms,
        track,
        samples,
    })
}

fn append_samples(data: &mut Vec<u8>, samples: &[i16; SAMPLES]) {
    for sample in samples {
        data.extend_from_slice(&sample.to_le_bytes());
    }
}

pub(crate) fn encode(packet: &Packet) -> io::Result<(u8, Vec<u8>)> {
    use Packet::*;
    let signal = match packet {
        Ring => 0,
        Answer => 1,
        Start => 2,
        End => 3,
        Ended => 4,
        NoAnswer => 5,
        Pulse => 6,
        TimedPulse {
            elapsed_ms,
            heard_ms,
            pause,
            paused,
        } => {
            let mut data = Vec::with_capacity(PULSE_SIZE);
            data.extend_from_slice(&elapsed_ms.to_be_bytes());
            data.extend_from_slice(&heard_ms.to_be_bytes());
            data.push(u8::from(*pause) | (u8::from(*paused) << 1));
            return Ok((TIMED_PULSE, data));
        }
        Screen(frame) => return frame.encode(),
        Audio { sequence, samples } => {
            let mut data = Vec::with_capacity(SIZE);
            data.extend_from_slice(&sequence.to_be_bytes());
            append_samples(&mut data, samples);
            return Ok((AUDIO, data));
        }
        Timed {
            elapsed_ms,
            track,
            samples,
        } => {
            let mut data = Vec::with_capacity(SOUND_SIZE);
            data.extend_from_slice(&elapsed_ms.to_be_bytes());
            let kind = match track {
                Track::Voice(sequence) => {
                    data.extend_from_slice(&sequence.to_be_bytes());
                    TIMED_VOICE
                }
                Track::Screen(view) => {
                    if view.share == 0 || view.watch == 0 {
                        return Err(io::ErrorKind::InvalidInput.into());
                    }
                    data.extend_from_slice(&view.share.to_be_bytes());
                    data.extend_from_slice(&view.watch.to_be_bytes());
                    TIMED_SOUND
                }
            };
            append_samples(&mut data, samples);
            return Ok((kind, data));
        }
    };
    Ok((SIGNAL, vec![signal]))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn audio_headers_and_pcm_have_fixed_sizes_and_byte_order() {
        let samples = || Box::new([-320; SAMPLES]);
        let view = View { share: 2, watch: 3 };
        let stamp = 0x0102030405060708;
        let timed = |track| Packet::Timed {
            elapsed_ms: stamp,
            track,
            samples: samples(),
        };
        for (packet, kind, prefix) in [
            (
                Packet::Audio {
                    sequence: 1,
                    samples: samples(),
                },
                13,
                vec![0, 0, 0, 1],
            ),
            (
                timed(Track::Voice(1)),
                15,
                vec![1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 1],
            ),
            (
                timed(Track::Screen(view)),
                16,
                vec![1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 2, 0, 0, 0, 3],
            ),
        ] {
            let (tag, data) = encode(&packet).unwrap();
            assert_eq!(tag, kind);
            assert_eq!(data.len(), prefix.len() + 640);
            assert!(data.starts_with(&prefix));
            assert_eq!(data[prefix.len()..], [0xc0, 0xfe].repeat(320));
            assert!(decode(tag, &data).unwrap() == packet);
            assert!(!valid(tag, data.len() - 1) && !valid(tag, data.len() + 1));
        }
    }

    #[test]
    fn only_the_two_audio_flow_flags_are_permitted() {
        for flag in 0..=u8::MAX {
            let mut raw = [0; PULSE_SIZE];
            raw[14..16].copy_from_slice(&[1, 2]);
            raw[16] = flag;
            let result = decode(17, &raw);
            if flag > 3 {
                assert!(result.is_err());
            } else {
                let packet = result.unwrap();
                assert!(
                    packet
                        == Packet::TimedPulse {
                            elapsed_ms: 0,
                            heard_ms: 258,
                            pause: flag & 1 != 0,
                            paused: flag & 2 != 0
                        }
                );
                assert_eq!(encode(&packet).unwrap(), (17, raw.to_vec()));
            }
        }
        assert!(!valid(17, 16) && !valid(17, 18));
    }
    #[test]
    fn timed_sound_requires_both_view_counters() {
        for view in [View { share: 0, watch: 1 }, View { share: 1, watch: 0 }] {
            let packet = Packet::Timed {
                elapsed_ms: 0,
                track: Track::Screen(view),
                samples: Box::new([0; SAMPLES]),
            };
            assert!(encode(&packet).is_err());
            let mut raw = [0; SOUND_SIZE];
            raw[8..12].copy_from_slice(&view.share.to_be_bytes());
            raw[12..16].copy_from_slice(&view.watch.to_be_bytes());
            assert!(decode(TIMED_SOUND, &raw).is_err());
        }
    }
}
