//! Test loa/micro cho Cài đặt cuộc gọi: phát âm báo thử, ghi thử mic nghe lại
//! A/B (gốc vs lọc ồn RNNoise) và loopback micro→loa trực tiếp.
//!
//! Thuần Rust, đa nền tảng, dùng lại hạ tầng sẵn có của [`crate::audio`]:
//! Linux qua `ffmpeg -f pulse` (fallback `cpal`/ALSA), Windows/macOS qua `cpal`
//! trực tiếp. Mọi hàm blocking này chạy trên luồng nền do tầng UI spawn —
//! tuyệt đối không gọi từ luồng UI GPUI.

#[cfg(target_os = "linux")]
use std::io::{Read, Write};
#[cfg(target_os = "linux")]
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(target_os = "linux")]
use std::sync::Mutex;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::audio::{frame_rms, CpalCapture, CpalPlayback, FRAME_SAMPLES, SAMPLE_RATE};
#[cfg(target_os = "linux")]
use crate::audio::{normalize_pulse_device, spawn_pulse_capture, spawn_pulse_playback};
use crate::denoise::{denoise_pcm_buffer, NoiseSuppressor};

/// Sinh âm báo thử loa êm tai dài ~1.6 s ở 16 kHz mono: hợp âm 3 nốt tăng dần
/// C5 (523.25 Hz) → E5 (659.25 Hz) → G5 (783.99 Hz) có hoà âm bậc 2 ấm áp,
/// đuôi ngân nhỏ dần tự nhiên cộng thêm 250 ms im lặng ở cuối để thiết bị
/// PulseAudio/WASAPI/CoreAudio xả sạch buffer, tuyệt đối không bị cụp tiếng.
pub fn generate_test_chime_pcm() -> Vec<i16> {
    fn note_env(t_ms: f32, start_ms: f32, dur_ms: f32, attack_ms: f32, decay_rate: f32) -> f32 {
        if t_ms < start_ms || t_ms >= start_ms + dur_ms {
            return 0.0;
        }
        let dt = t_ms - start_ms;
        let raised = |x: f32| 0.5 - 0.5 * (std::f32::consts::PI * x).cos();
        let attack = raised((dt / attack_ms).clamp(0.0, 1.0));
        let exp_decay = (-dt / decay_rate).exp();
        let release_window = 110.0;
        let release = raised(((start_ms + dur_ms - t_ms) / release_window).clamp(0.0, 1.0));
        attack * exp_decay * release
    }
    let sound_ms = 1350.0f32;
    let tail_silence_ms = 250.0f32;
    let total = ((sound_ms + tail_silence_ms) * SAMPLE_RATE as f32 / 1000.0) as usize; // 25600 mẫu = 1.6s
    let amp = 0.28 * i16::MAX as f32;
    (0..total)
        .map(|i| {
            let t_ms = i as f32 * 1000.0 / SAMPLE_RATE as f32;
            if t_ms >= sound_ms {
                return 0;
            }
            let tone = |freq: f32, env: f32| -> f32 {
                if env <= 0.0 {
                    return 0.0;
                }
                let w = t_ms * freq * std::f32::consts::TAU / 1000.0;
                (w.sin() + 0.18 * (2.0 * w).sin()) * env
            };
            let n1 = tone(523.25, note_env(t_ms, 0.0, 620.0, 18.0, 260.0));
            let n2 = tone(659.25, note_env(t_ms, 260.0, 720.0, 20.0, 300.0));
            let n3 = tone(783.99, note_env(t_ms, 520.0, 830.0, 24.0, 340.0));
            ((n1 + n2 + n3) * amp)
                .round()
                .clamp(i16::MIN as f32, i16::MAX as f32) as i16
        })
        .collect()
}

/// Quy đổi PCM sang mức `[0.0..=1.0]` mượt cho thanh VU meter.
pub fn pcm_level_norm(pcm: &[i16]) -> f32 {
    (frame_rms(pcm) as f32 / 6000.0).clamp(0.0, 1.0)
}

fn clamped_duration_ms(duration_ms: u32) -> u32 {
    duration_ms.clamp(500, 10_000)
}

// ---------------------------------------------------------------------------
// Nguồn thu/phát dùng chung: Pulse (Linux) → fallback cpal
// ---------------------------------------------------------------------------

enum CaptureSource {
    #[cfg(target_os = "linux")]
    Pulse { child: Arc<Mutex<Option<Child>>>, stdout: ChildStdout },
    Cpal(CpalCapture),
}

impl CaptureSource {
    fn open(input_device: &str) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        {
            if let Some(mut child) = spawn_pulse_capture(&normalize_pulse_device(input_device)) {
                if let Some(stdout) = child.stdout.take() {
                    return Ok(Self::Pulse {
                        child: Arc::new(Mutex::new(Some(child))),
                        stdout,
                    });
                }
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        CpalCapture::open(input_device)
            .map(Self::Cpal)
            .ok_or_else(|| format!("không mở được micro {input_device:?}"))
    }

    #[cfg(target_os = "linux")]
    fn pulse_child_handle(&self) -> Option<Arc<Mutex<Option<Child>>>> {
        match self {
            Self::Pulse { child, .. } => Some(child.clone()),
            Self::Cpal(_) => None,
        }
    }

    fn recv(&mut self, stop: &AtomicBool, reload: &AtomicBool) -> Option<Vec<i16>> {
        #[cfg(target_os = "linux")]
        if let Self::Pulse { stdout, .. } = self {
            let mut raw = [0u8; FRAME_SAMPLES * 2];
            stdout.read_exact(&mut raw).ok()?;
            return Some(
                raw.chunks_exact(2)
                    .map(|c| i16::from_le_bytes([c[0], c[1]]))
                    .collect(),
            );
        }
        match self {
            Self::Cpal(cap) => cap.recv_frame(stop, reload),
            #[cfg(target_os = "linux")]
            Self::Pulse { .. } => None,
        }
    }
}

impl Drop for CaptureSource {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Self::Pulse { child, .. } = self {
            if let Some(mut c) = child.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

enum PlaybackSource {
    #[cfg(target_os = "linux")]
    Pulse { child: Child, stdin: Option<ChildStdin> },
    Cpal(CpalPlayback),
}

impl PlaybackSource {
    fn open(output_device: &str) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        if let Some((child, stdin)) =
            spawn_pulse_playback(&normalize_pulse_device(output_device))
        {
            return Ok(Self::Pulse { child, stdin: Some(stdin) });
        }
        CpalPlayback::open(output_device)
            .map(Self::Cpal)
            .ok_or_else(|| format!("không mở được loa {output_device:?}"))
    }

    fn write(&mut self, pcm: &[i16]) -> bool {
        #[cfg(target_os = "linux")]
        if let Self::Pulse { stdin, .. } = self {
            let Some(stdin) = stdin.as_mut() else { return false };
            let mut bytes = [0u8; FRAME_SAMPLES * 2];
            for (dst, s) in bytes.chunks_exact_mut(2).zip(pcm) {
                dst.copy_from_slice(&s.to_le_bytes());
            }
            return stdin.write_all(&bytes).is_ok() && stdin.flush().is_ok();
        }
        match self {
            Self::Cpal(pb) => pb.write_pcm_16k(pcm),
            #[cfg(target_os = "linux")]
            Self::Pulse { .. } => false,
        }
    }

    /// Kết thúc tự nhiên: đóng stdin để ffmpeg xả nốt buffer rồi chờ tiến
    /// trình kết thúc (tối đa 750 ms) hoặc chờ ring buffer cpal xả nốt (~220 ms)
    /// thay vì kill/drop cắt đuôi âm.
    fn finish(&mut self) {
        #[cfg(target_os = "linux")]
        if let Self::Pulse { child, stdin } = self {
            drop(stdin.take());
            for _ in 0..75 {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => thread::sleep(Duration::from_millis(10)),
                }
            }
            return;
        }
        if matches!(self, Self::Cpal(_)) {
            thread::sleep(Duration::from_millis(220));
        }
    }
}

impl Drop for PlaybackSource {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Self::Pulse { child, stdin } = self {
            drop(stdin.take());
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ---------------------------------------------------------------------------
// Phát PCM / âm báo thử
// ---------------------------------------------------------------------------

/// Phát buffer PCM 16 kHz mono ra đúng `output_device` theo từng khung
/// `FRAME_SAMPLES` (320 mẫu = 20 ms), kiểm tra `stop` ở mỗi khung để ngắt
/// tức thì và nhịp hoá theo thời gian thực (~20 ms/khung).
pub fn play_pcm_sample(output_device: &str, pcm: &[i16], stop: Arc<AtomicBool>) -> Result<(), String> {
    let mut player = PlaybackSource::open(output_device)?;
    let started = Instant::now();
    for (idx, chunk) in pcm.chunks(FRAME_SAMPLES).enumerate() {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut frame = [0i16; FRAME_SAMPLES];
        frame[..chunk.len()].copy_from_slice(chunk);
        if !player.write(&frame) {
            return Err(format!("phát âm tới loa {output_device:?} thất bại"));
        }
        let target = started + Duration::from_millis(((idx + 1) * 20) as u64);
        let now = Instant::now();
        if target > now {
            thread::sleep(target - now);
        }
    }
    if !stop.load(Ordering::Relaxed) {
        player.finish();
    }
    Ok(())
}

/// Phát âm báo thử loa mặc định ([`generate_test_chime_pcm`]) ra `output_device`.
pub fn play_test_tone(output_device: &str, stop: Arc<AtomicBool>) -> Result<(), String> {
    play_pcm_sample(output_device, &generate_test_chime_pcm(), stop)
}

// ---------------------------------------------------------------------------
// Ghi thử mic (A/B gốc vs lọc ồn)
// ---------------------------------------------------------------------------

/// Kết quả ghi thử mic: bản gốc và bản đã lọc ồn RNNoise tương ứng.
pub struct MicSample {
    pub raw_pcm: Vec<i16>,
    pub denoised_pcm: Vec<i16>,
}

/// Ghi thử micro trong `duration_ms` (giới hạn 500..=10_000, UI dùng 4000 ms),
/// cập nhật mức VU qua `level_bits` theo từng khung 320 mẫu, dừng sớm khi
/// `stop` bật. Luôn giải phóng tiến trình capture và đặt `level_bits` về 0
/// trước khi trả về, kể cả khi lỗi.
pub fn record_mic_sample(
    input_device: &str,
    duration_ms: u32,
    level_bits: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
) -> Result<MicSample, String> {
    let total_samples =
        clamped_duration_ms(duration_ms) as usize * SAMPLE_RATE as usize / 1000;
    let mut source = match CaptureSource::open(input_device) {
        Ok(s) => s,
        Err(e) => {
            level_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
            return Err(e);
        }
    };
    let reload = AtomicBool::new(false);
    let mut raw_pcm: Vec<i16> = Vec::with_capacity(total_samples);
    while raw_pcm.len() < total_samples && !stop.load(Ordering::Relaxed) {
        let Some(frame) = source.recv(&stop, &reload) else {
            break;
        };
        level_bits.store(pcm_level_norm(&frame).to_bits(), Ordering::Relaxed);
        raw_pcm.extend_from_slice(&frame);
    }
    raw_pcm.truncate(total_samples);
    drop(source);
    level_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
    if raw_pcm.is_empty() && !stop.load(Ordering::Relaxed) {
        return Err(format!("không thu được âm thanh từ micro {input_device:?}"));
    }
    let denoised_pcm = denoise_pcm_buffer(&raw_pcm);
    Ok(MicSample { raw_pcm, denoised_pcm })
}

// ---------------------------------------------------------------------------
// Live loopback micro → loa (kèm lọc ồn bật/tắt trực tiếp)
// ---------------------------------------------------------------------------

/// Loopback trực tiếp micro→loa trên luồng nền: mỗi khung 320 mẫu cập nhật
/// `level_bits`, lọc ồn RNNoise khi `denoise` bật, rồi đẩy thẳng sang
/// playback với độ trễ tối thiểu (không qua Opus/mạng).
pub struct LiveMicLoopback {
    stop: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    capture_child: Option<Arc<Mutex<Option<Child>>>>,
    worker: Option<thread::JoinHandle<()>>,
    level_bits: Arc<AtomicU32>,
}

impl LiveMicLoopback {
    pub fn start(
        input_device: &str,
        output_device: &str,
        denoise: Arc<AtomicBool>,
        level_bits: Arc<AtomicU32>,
    ) -> Result<Self, String> {
        // Mở thiết bị đồng bộ để báo lỗi ngay cho UI, vòng lặp đẩy khung
        // chạy trên luồng nền riêng.
        let mut capture = CaptureSource::open(input_device)?;
        #[cfg(target_os = "linux")]
        let capture_child = capture.pulse_child_handle();
        let mut playback = PlaybackSource::open(output_device)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let level_thread = level_bits.clone();
        let worker = thread::spawn(move || {
            let mut denoiser = NoiseSuppressor::new();
            let reload = AtomicBool::new(false);
            while !stop_thread.load(Ordering::Relaxed) {
                let Some(mut frame) = capture.recv(&stop_thread, &reload) else {
                    break;
                };
                level_thread.store(pcm_level_norm(&frame).to_bits(), Ordering::Relaxed);
                if denoise.load(Ordering::Relaxed) {
                    denoiser.process(&mut frame);
                }
                if !playback.write(&frame) {
                    break;
                }
            }
            level_thread.store(0.0f32.to_bits(), Ordering::Relaxed);
            // capture/playback drop tại đây → kill tiến trình Pulse tương ứng.
        });
        Ok(Self {
            stop,
            #[cfg(target_os = "linux")]
            capture_child,
            worker: Some(worker),
            level_bits,
        })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        #[cfg(target_os = "linux")]
        let killed_child = self
            .capture_child
            .take()
            .and_then(|cell| cell.lock().unwrap_or_else(|e| e.into_inner()).take());
        #[cfg(target_os = "linux")]
        if let Some(mut c) = killed_child {
            let _ = c.kill();
            let worker = self.worker.take();
            let _ = thread::spawn(move || {
                let _ = c.wait();
                if let Some(w) = worker {
                    let _ = w.join();
                }
            });
            self.level_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
            return;
        }
        if let Some(worker) = self.worker.take() {
            let _ = thread::spawn(move || {
                let _ = worker.join();
            });
        }
        self.level_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
    }
}

impl Drop for LiveMicLoopback {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chime_is_full_length_safe_and_click_free() {
        let pcm = generate_test_chime_pcm();
        assert!(!pcm.is_empty());
        assert_eq!(pcm.len(), 25_600, "1.6 s ở 16 kHz (gồm 250 ms đệm im lặng cuối)");
        let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(peak > 6_000, "chime quá nhỏ: peak={peak}");
        assert!(
            u32::from(peak) <= (0.75 * i16::MAX as f32) as u32,
            "chime vượt biên độ an toàn: peak={peak}"
        );
        let head = pcm[..16].iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        let tail = pcm[pcm.len() - 3_200..]
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(head < 500, "điểm đầu phải gần 0 để không click/pop: {head}");
        assert_eq!(tail, 0, "đuôi 200 ms cuối phải im lặng tuyệt đối để không cụp tiếng");
    }

    #[test]
    fn level_norm_zero_for_silence_and_capped_for_full_scale() {
        assert_eq!(pcm_level_norm(&[]), 0.0);
        assert_eq!(pcm_level_norm(&[0; FRAME_SAMPLES]), 0.0);
        let full = vec![i16::MAX; FRAME_SAMPLES];
        assert!(pcm_level_norm(&full) <= 1.0);
        assert_eq!(pcm_level_norm(&full), 1.0);
    }

    #[test]
    fn record_duration_is_clamped() {
        assert_eq!(clamped_duration_ms(0), 500);
        assert_eq!(clamped_duration_ms(4_000), 4_000);
        assert_eq!(clamped_duration_ms(99_999), 10_000);
    }
}
