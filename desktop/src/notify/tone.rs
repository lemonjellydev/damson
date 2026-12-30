//! Original sounds, calculated once as WAV data that both systems can play.

use std::f32::consts::TAU;
use std::sync::OnceLock;

const RATE: u32 = 22_050;
/// Peak level. Alerts stay below the level of speech in a call.
const LEVEL: f32 = 0.28;

/// Start in seconds, frequency in hertz and time constant of the decay.
type Note = (f32, f32, f32);

pub fn message() -> &'static [u8] {
    static WAVE: OnceLock<Vec<u8>> = OnceLock::new();
    WAVE.get_or_init(|| wave(0.45, &[(0.0, 659.26, 0.07), (0.09, 987.77, 0.11)]))
}

/// One period of the ring, including the silence before it repeats.
pub fn call() -> &'static [u8] {
    static WAVE: OnceLock<Vec<u8>> = OnceLock::new();
    const NOTES: [Note; 6] = [
        (0.0, 523.25, 0.16),
        (0.18, 659.26, 0.16),
        (0.36, 783.99, 0.22),
        (0.8, 523.25, 0.16),
        (0.98, 659.26, 0.16),
        (1.16, 783.99, 0.3),
    ];
    WAVE.get_or_init(|| wave(3.0, &NOTES))
}

fn wave(seconds: f32, notes: &[Note]) -> Vec<u8> {
    let count = (seconds * RATE as f32) as u32;
    let bytes = count * 2;
    let mut wav = Vec::with_capacity(44 + bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    // PCM with one channel.
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&(RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&bytes.to_le_bytes());
    for i in 0..count {
        let now = i as f32 / RATE as f32;
        let sum: f32 = notes.iter().map(|note| sample(now, *note)).sum();
        // Fade out so the end of the data never clicks.
        let end = ((count - i) as f32 / (RATE as f32 * 0.02)).min(1.0);
        let value = (sum * LEVEL * end).clamp(-1.0, 1.0);
        wav.extend_from_slice(&((value * f32::from(i16::MAX)) as i16).to_le_bytes());
    }
    wav
}

/// A soft bell: a sine with two weaker overtones and a short attack.
fn sample(now: f32, (start, pitch, decay): Note) -> f32 {
    let t = now - start;
    if t < 0.0 {
        return 0.0;
    }
    let tone = |multiple: f32, level: f32, fade: f32| {
        level * (TAU * pitch * multiple * t).sin() * (-t / (decay * fade)).exp()
    };
    let attack = (t / 0.004).min(1.0);
    attack * (tone(1.0, 0.8, 1.0) + tone(2.0, 0.15, 0.6) + tone(3.0, 0.05, 0.4))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sounds_are_complete_wav_files_without_clicks_or_clipping() {
        for wav in [message(), call()] {
            let size = |at: usize| u32::from_le_bytes(wav[at..at + 4].try_into().unwrap());
            assert_eq!((&wav[..4], &wav[8..16]), (&b"RIFF"[..], &b"WAVEfmt "[..]));
            assert_eq!(size(4) as usize, wav.len() - 8);
            assert_eq!(size(40) as usize, wav.len() - 44);
            let (samples, rest) = wav[44..].as_chunks::<2>();
            assert!(rest.is_empty());
            let samples: Vec<_> = samples.iter().map(|b| i16::from_le_bytes(*b)).collect();
            let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap();
            assert!((4_000..16_000).contains(&peak), "{peak}");
            let ends = [samples[0], *samples.last().unwrap()];
            assert!(ends.iter().all(|s| s.unsigned_abs() < 200), "{ends:?}");
        }
    }
}
