//! Whether somebody is speaking, judged on this computer from the loudness of
//! each 20 ms block. Nothing about it is sent.
use std::time::{Duration, Instant};

/// Quietest speech, as the root mean square of 16-bit samples. About -46 dB.
const LEAST: f32 = 160.0;
/// How many times louder than the background speech has to be.
const ABOVE: f32 = 3.0;
/// The background estimate follows a quieter block at once and otherwise grows
/// by this factor, so a fan is ignored after a few seconds. Speech has enough
/// short gaps to keep the estimate low.
const RISE: f32 = 1.01;
/// Loud blocks in a row that start speech. Shorter sounds are clicks.
const START: u8 = 3;
/// Bridges the gaps between words.
const HOLD: Duration = Duration::from_millis(350);

pub(super) struct Speech {
    background: f32,
    loud: u8,
    until: Option<Instant>,
}

impl Default for Speech {
    fn default() -> Self {
        Self {
            background: LEAST / ABOVE,
            loud: 0,
            until: None,
        }
    }
}

impl Speech {
    pub(super) fn hear(&mut self, now: Instant, samples: &[i16]) {
        let sum: f32 = samples.iter().map(|s| f32::from(*s).powi(2)).sum();
        let level = (sum / samples.len().max(1) as f32).sqrt();
        self.background = level.min(self.background * RISE).max(LEAST / ABOVE);
        if level < self.background * ABOVE {
            self.loud = 0;
            return;
        }
        self.loud = (self.loud + 1).min(START);
        if self.loud == START {
            self.until = Some(now + HOLD);
        }
    }

    /// Forget the speaker at once, but keep the estimate of the background.
    pub(super) fn stop(&mut self) {
        (self.loud, self.until) = (0, None);
    }

    pub(super) fn active(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: Duration = Duration::from_millis(20);

    /// Feed blocks of these levels and return whether each one counts as speech.
    fn run(levels: impl IntoIterator<Item = i16>) -> Vec<bool> {
        let (mut speech, mut now) = (Speech::default(), Instant::now());
        let one = |level: i16| {
            now += BLOCK;
            let wave: Vec<i16> = (0..320)
                .map(|i| if i % 2 == 0 { level } else { -level })
                .collect();
            speech.hear(now, &wave);
            speech.active(now)
        };
        levels.into_iter().map(one).collect()
    }

    #[test]
    fn speech_starts_after_a_moment_and_bridges_short_gaps() {
        let words = [vec![2000; 10], vec![0; 12], vec![2000; 10], vec![0; 30]].concat();
        let seen = run(words);
        assert_eq!(seen[..3], [false, false, true]);
        assert!(seen[3..32].iter().all(|on| *on), "a gap between words");
        // The last loud block is number 31, and 350 ms are 17 blocks.
        assert!(seen[48] && !seen[49], "{seen:?}");
        assert!(seen[49..].iter().all(|on| !on));
    }

    #[test]
    fn silence_clicks_and_quiet_noise_are_not_speech() {
        assert!(run(vec![0; 50]).iter().all(|on| !on));
        assert!(run(vec![150; 500]).iter().all(|on| !on));
        let clicks = (0..500).map(|i| if i % 10 < 2 { 20_000 } else { 0 });
        assert!(run(clicks).iter().all(|on| !on));
    }

    #[test]
    fn a_steady_noise_is_ignored_after_a_while_but_speech_over_it_is_not() {
        let fan = vec![900; 400];
        let seen = run([fan, vec![6000; 20]].concat());
        assert!(!seen[300..400].contains(&true), "the fan still counts");
        assert!(seen[402]);
        // A long talk with the usual gaps between syllables stays visible.
        let talk = (0..3000).map(|i| if i % 25 < 20 { 3000 } else { 40 });
        assert!(run(talk).iter().skip(3).all(|on| *on));
    }

    #[test]
    fn extreme_and_empty_blocks_are_safe() {
        let mut speech = Speech::default();
        let now = Instant::now();
        speech.hear(now, &[]);
        assert!(!speech.active(now));
        for _ in 0..START {
            speech.hear(now, &[i16::MIN; 320]);
        }
        assert!(speech.active(now));
        speech.stop();
        assert!(!speech.active(now));
    }
}
