use nnnoiseless::DenoiseState;

use crate::audio::{SAMPLE_RATE, FRAME_SAMPLES};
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
            *dst = s.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        }
    }
}

/// Chạy RNNoise trên toàn bộ buffer PCM 16 kHz mono bằng một
/// [`NoiseSuppressor`] duy nhất, theo từng khung `FRAME_SAMPLES` mẫu.
/// Khung cuối ngắn hơn một khung đầy sẽ được đệm `0i16` cho đủ 320 mẫu
/// rồi cắt đúng về độ dài gốc, nên đầu ra luôn giữ nguyên `raw.len()`.
pub fn denoise_pcm_buffer(raw: &[i16]) -> Vec<i16> {
    if raw.is_empty() {
        return Vec::new();
    }
    let mut suppressor = NoiseSuppressor::new();
    let mut out = Vec::with_capacity(raw.len());
    for chunk in raw.chunks(FRAME_SAMPLES) {
        let mut frame = chunk.to_vec();
        frame.resize(FRAME_SAMPLES, 0);
        suppressor.process(&mut frame);
        frame.truncate(chunk.len());
        out.extend_from_slice(&frame);
    }
    out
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

    #[test]
    fn denoise_pcm_buffer_preserves_length_for_all_sizes() {
        for len in [0usize, 100, 320, 1000] {
            let raw: Vec<i16> = (0..len).map(|i| (i % 7) as i16 * 100).collect();
            assert_eq!(denoise_pcm_buffer(&raw).len(), len, "len={len}");
        }
    }

    #[test]
    fn denoise_pcm_buffer_reduces_steady_noise() {
        // Nhiễu trắng giả định qua LCG — cùng trường hợp steady-noise ở trên
        // nhưng đi qua đường buffer (một suppressor cho toàn bộ PCM).
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let raw: Vec<i16> = (0..100 * FRAME_SAMPLES)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (((seed >> 40) as f32 / (1u32 << 23) as f32 - 1.0) * 2_000.0) as i16
            })
            .collect();
        let out = denoise_pcm_buffer(&raw);
        assert_eq!(out.len(), raw.len());
        let warm = 25 * FRAME_SAMPLES;
        let raw_rms = frame_rms(&raw[warm..]) as f32;
        let out_rms = frame_rms(&out[warm..]) as f32;
        assert!(
            out_rms < raw_rms * 0.35,
            "denoised RMS {out_rms} không giảm đủ so với raw {raw_rms}"
        );
    }
}
