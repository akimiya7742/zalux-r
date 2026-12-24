use nnnoiseless::DenoiseState;

use crate::audio::SAMPLE_RATE;
use crate::resample::StreamingResampler;

const RNNOISE_RATE: u32 = 48_000;

pub struct NoiseSuppressor {
    up: StreamingResampler,
    down: StreamingResampler,
    state: Box<DenoiseState<'static>>,
    wide: Vec<f32>,
    clean: Vec<f32>,
    narrow: Vec<f32>,
}

impl Default for NoiseSuppressor {
    fn default() -> Self {
        Self::new()
    }
}

impl NoiseSuppressor {
    pub fn new() -> Self {
        Self {
            up: StreamingResampler::new(SAMPLE_RATE, RNNOISE_RATE),
            down: StreamingResampler::new(RNNOISE_RATE, SAMPLE_RATE),
            state: DenoiseState::new(),
            wide: Vec::new(),
            clean: Vec::new(),
            narrow: Vec::new(),
        }
    }

    pub fn process(&mut self, pcm: &mut [i16]) {
        debug_assert_eq!(pcm.len() * 3 % DenoiseState::FRAME_SIZE, 0);
        self.narrow.clear();
        self.narrow.extend(pcm.iter().map(|&s| s as f32));
        self.wide.clear();
        self.up.process(&self.narrow, &mut self.wide);

        self.clean.resize(self.wide.len(), 0.0);
        for (out, input) in self
            .clean
            .chunks_exact_mut(DenoiseState::FRAME_SIZE)
            .zip(self.wide.chunks_exact(DenoiseState::FRAME_SIZE))
        {
            self.state.process_frame(out, input);
        }

        self.narrow.clear();
        self.down.process(&self.clean, &mut self.narrow);
        for (dst, s) in pcm.iter_mut().zip(&self.narrow) {
            *dst = s.round() as i16;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{frame_rms, FRAME_SAMPLES};

    const FRAMES: usize = 200;
    const WARM_UP: usize = 25;

    fn noise(amplitude: f32) -> Vec<f32> {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        (0..FRAMES * FRAME_SAMPLES)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                ((seed >> 40) as f32 / (1u32 << 23) as f32 - 1.0) * amplitude
            })
            .collect()
    }

    fn voiced(frame: usize) -> bool {
        frame / 25 % 2 == 1
    }

    fn voice() -> Vec<f32> {
        let mut phase = 0.0f32;
        (0..FRAMES * FRAME_SAMPLES)
            .map(|i| {
                if !voiced(i / FRAME_SAMPLES) {
                    return 0.0;
                }
                let t = i as f32 / SAMPLE_RATE as f32;
                let pitch = 140.0 + 25.0 * (2.0 * std::f32::consts::PI * 2.5 * t).sin();
                phase = (phase + pitch / SAMPLE_RATE as f32).fract();
                let syllable = 0.6 + 0.4 * (2.0 * std::f32::consts::PI * 4.0 * t).sin();
                let harmonics: f32 = (1..=20)
                    .map(|h| {
                        let hz = pitch * h as f32;
                        let formants = [(600.0, 150.0), (1_200.0, 200.0), (2_500.0, 300.0)]
                            .iter()
                            .map(|(f, w)| (-((hz - f) / w).powi(2)).exp())
                            .sum::<f32>();
                        (0.05 + formants) * (2.0 * std::f32::consts::PI * phase * h as f32).sin()
                    })
                    .sum();
                harmonics * syllable * 3_500.0
            })
            .collect()
    }

    fn mean_rms(frames: &[Vec<i16>], keep: impl Fn(usize) -> bool) -> f32 {
        let levels: Vec<f32> = frames
            .iter()
            .enumerate()
            .filter(|(i, _)| *i >= WARM_UP && keep(*i))
            .map(|(_, f)| frame_rms(f) as f32)
            .collect();
        levels.iter().sum::<f32>() / levels.len() as f32
    }

    fn to_frames(samples: &[f32]) -> Vec<Vec<i16>> {
        samples
            .chunks(FRAME_SAMPLES)
            .map(|c| c.iter().map(|&s| s as i16).collect())
            .collect()
    }

    fn denoise(mut frames: Vec<Vec<i16>>) -> Vec<Vec<i16>> {
        let mut ns = NoiseSuppressor::new();
        for f in &mut frames {
            ns.process(f);
            assert_eq!(f.len(), FRAME_SAMPLES);
        }
        frames
    }

    #[test]
    fn steady_noise_drops_by_at_least_15_db() {
        let before = to_frames(&noise(2_000.0));
        let after = denoise(before.clone());
        let cut = 20.0 * (mean_rms(&before, |_| true) / mean_rms(&after, |_| true).max(0.1)).log10();
        assert!(cut >= 15.0, "noise only dropped by {cut:.1} dB");
    }

    #[test]
    fn noisy_voice_keeps_the_voice_and_quiets_the_gaps() {
        let mixed: Vec<f32> = voice().iter().zip(noise(500.0)).map(|(v, n)| v + n).collect();
        let before = to_frames(&mixed);
        let after = denoise(before.clone());
        let steady_voice = |i: usize| voiced(i) && i % 25 >= 5;
        let steady_gap = |i: usize| !voiced(i) && i % 25 >= 10;

        let voice_change =
            20.0 * (mean_rms(&after, steady_voice) / mean_rms(&before, steady_voice)).log10();
        assert!(voice_change.abs() < 6.0, "voice changed by {voice_change:.1} dB");
        let gap_cut = 20.0
            * (mean_rms(&before, steady_gap) / mean_rms(&after, steady_gap).max(0.1)).log10();
        assert!(gap_cut >= 10.0, "gaps only dropped by {gap_cut:.1} dB");
    }

    #[test]
    fn silence_stays_silent() {
        let after = denoise(vec![vec![0; FRAME_SAMPLES]; 50]);
        assert!(after.iter().flatten().all(|&s| s == 0));
    }
}
