//! Control and 20 ms mono blocks on a live, authenticated call.
pub mod screen;
use screen::Screen;
use std::io;
pub const SAMPLES: usize = 320;
pub type Samples = Box<[i16; SAMPLES]>;
const SIGNAL: u8 = 12;
const AUDIO: u8 = 13;
const SIZE: usize = 4 + 2 * SAMPLES;

#[derive(PartialEq, Eq)]
pub enum Packet {
    Ring,
    Answer,
    Start,
    End,
    Ended,
    NoAnswer,
    Pulse,
    Screen(Screen),
    Audio { sequence: u32, samples: Samples },
}

pub(crate) fn valid(kind: u8, size: usize) -> bool {
    matches!((kind, size), (SIGNAL, 1) | (AUDIO, SIZE))
        || (kind == screen::KIND && screen::valid_size(size))
}
pub(crate) fn decode(kind: u8, payload: &[u8]) -> io::Result<Packet> {
    if !valid(kind, payload.len()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    use Packet::*;
    if kind == screen::KIND {
        return screen::Screen::decode(payload).map(Screen);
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
    let sequence = u32::from_be_bytes(payload[..4].try_into().unwrap());
    let mut samples = Box::new([0; SAMPLES]);
    for (sample, bytes) in samples
        .iter_mut()
        .zip(payload[4..].as_chunks::<2>().0.iter())
    {
        *sample = i16::from_le_bytes([bytes[0], bytes[1]]);
    }
    Ok(Audio { sequence, samples })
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
        Screen(frame) => return frame.encode(),
        Audio { sequence, samples } => {
            let mut data = Vec::with_capacity(SIZE);
            data.extend_from_slice(&sequence.to_be_bytes());
            for sample in samples.iter() {
                data.extend_from_slice(&sample.to_le_bytes());
            }
            return Ok((AUDIO, data));
        }
    };
    Ok((SIGNAL, vec![signal]))
}
