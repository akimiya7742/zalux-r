use std::f64::consts::PI;

const HALF_WIDTH: usize = 32;
const CUTOFF: f64 = 0.94;

pub struct StreamingResampler {
    up: usize,
    down: usize,
    taps: usize,
    coeffs: Vec<f32>,
    history: Vec<f32>,
    pos: usize,
    phase: usize,
}

impl StreamingResampler {
    pub fn new(from: u32, to: u32) -> Self {
        let (from, to) = (from.max(1) as usize, to.max(1) as usize);
        let g = gcd(from, to);
        let (up, down) = (to / g, from / g);
        let scale = (from as f64 / to as f64).max(1.0);
        let taps = (2.0 * HALF_WIDTH as f64 * scale).ceil() as usize;
        let coeffs = if up == down {
            Vec::new()
        } else {
            build_coeffs(up, taps, CUTOFF / scale)
        };
        Self {
            up,
            down,
            taps,
            coeffs,
            history: vec![0.0; taps - 1],
            pos: 0,
            phase: 0,
        }
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.up == self.down {
            out.extend_from_slice(input);
            return;
        }
        self.history.extend_from_slice(input);
        while self.pos < input.len() {
            let row = &self.coeffs[self.phase * self.taps..][..self.taps];
            let window = &self.history[self.pos..][..self.taps];
            out.push(row.iter().zip(window).map(|(c, s)| c * s).sum());
            self.phase += self.down;
            self.pos += self.phase / self.up;
            self.phase %= self.up;
        }
        self.pos -= input.len();
        self.history.drain(..input.len());
    }
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

fn build_coeffs(up: usize, taps: usize, cutoff: f64) -> Vec<f32> {
    let width = taps as f64;
    let mut coeffs = Vec::with_capacity(up * taps);
    for phase in 0..up {
        let row: Vec<f64> = (0..taps)
            .map(|i| {
                let age = (taps - 1 - i) as f64 + phase as f64 / up as f64;
                let t = (age - width / 2.0) * cutoff;
                let sinc = if t.abs() < 1e-9 {
                    1.0
                } else {
                    (PI * t).sin() / (PI * t)
                };
                let w = 2.0 * PI * age / width;
                sinc * (0.42 - 0.5 * w.cos() + 0.08 * (2.0 * w).cos())
            })
            .collect();
        let sum: f64 = row.iter().sum();
        coeffs.extend(row.iter().map(|c| (c / sum) as f32));
    }
    coeffs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, hz: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin())
            .collect()
    }

    fn convert(from: u32, to: u32, input: &[f32], chunk: usize) -> Vec<f32> {
        let mut rs = StreamingResampler::new(from, to);
        let mut out = Vec::new();
        for c in input.chunks(chunk) {
            rs.process(c, &mut out);
        }
        out
    }

    fn level_db(samples: &[f32]) -> f32 {
        let s = &samples[200..];
        10.0 * (2.0 * s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32).log10()
    }

    #[test]
    fn downsampling_keeps_voice_and_removes_aliases() {
        for from in [44_100, 48_000, 96_000] {
            let len = from as usize / 2;
            let voice = level_db(&convert(from, 16_000, &tone(from, 1_000.0, len), 480));
            assert!(voice.abs() < 1.0, "{from}: 1 kHz changed by {voice} dB");
            let alias = level_db(&convert(from, 16_000, &tone(from, 10_000.0, len), 480));
            assert!(alias < -40.0, "{from}: 10 kHz only down to {alias} dB");
        }
    }

    #[test]
    fn chunk_size_does_not_change_the_output() {
        for (from, to) in [(44_100, 16_000), (48_000, 16_000), (16_000, 48_000), (16_000, 44_100)] {
            let input = tone(from, 700.0, 9_600);
            let whole = convert(from, to, &input, input.len());
            for chunk in [1, 97, 320] {
                assert_eq!(convert(from, to, &input, chunk), whole, "{from}->{to} by {chunk}");
            }
        }
    }

    #[test]
    fn integer_ratios_give_exact_frame_sizes() {
        let mut up = StreamingResampler::new(16_000, 48_000);
        let mut down = StreamingResampler::new(48_000, 16_000);
        for _ in 0..5 {
            let (mut hi, mut lo) = (Vec::new(), Vec::new());
            up.process(&[0.1; 320], &mut hi);
            assert_eq!(hi.len(), 960);
            down.process(&hi, &mut lo);
            assert_eq!(lo.len(), 320);
        }
    }

    #[test]
    fn equal_rates_pass_through() {
        let input = tone(16_000, 440.0, 320);
        assert_eq!(convert(16_000, 16_000, &input, 100), input);
    }
}
