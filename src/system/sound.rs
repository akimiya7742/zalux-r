//! Quản lý âm báo tin nhắn và nhạc chuông cuộc gọi cho Zalux:
//!
//! - Thư mục âm thanh người dùng: `$XDG_DATA_HOME/zalux/sounds` (hoặc thư mục dữ liệu OS tương ứng);
//! - Cấu hình lựa chọn chuông được lưu đồng bộ vào `shell-settings.json` và `za-setup.json`;
//! - **Không nhúng asset độc quyền Zalo**: không có file nào trong repo,
//!   function [`placeholder_wav`] sinh một tiếng "ding" tổng hợp (PCM sine)
//!   ghi ra `noti-default.wav` để app vẫn có âm; user tự thả thêm
//!   `noti-*.mp3` / `ringtone-*.mp3` vào sounds dir (README đi kèm).
//! - Playback: không kéo GStreamer bindings vào build; phát qua CLI player
//!   có sẵn, ưu tiên GStreamer (`gst-play-1.0`) → PipeWire/Pulse → ALSA →
//!   ffmpeg/mpg123/mpv/vlc. Không có player nào → silently skip.

use std::fs;
use std::path::{Path, PathBuf};

#[cfg(not(target_os = "windows"))]
use tracing::debug;
use serde_json::Value;

use super::window_state::{self, sanitize_file_name, ShellSettings};

pub const PLACEHOLDER_FILE: &str = "noti-default.wav";

/// Thư mục âm thanh theo chuẩn dữ liệu XDG của ứng dụng (`zalux`, cho phép
/// lại được; cho phép override bằng env cho test).
pub fn sounds_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("ZALUX_SOUNDS_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(p) = std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
        {
            return p.join("zalux").join("sounds");
        }
    }
    #[cfg(target_os = "macos")]
    {
        return dirs_home()
            .join("Library")
            .join("Application Support")
            .join("zalux")
            .join("sounds");
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| dirs_home().join(".local").join("share"));
    base.join("zalux").join("sounds")
}

/// Thư mục cấu hình người dùng của ứng dụng (hỗ trợ ghi đè qua biến môi trường khi test).
/// không link vào binary UI; giữ nguyên thứ tự ưu tiên env).
// API cho UI/settings ở slice sau — chưa có call-site trong binary.
#[allow(dead_code)]
pub fn call_engine_config_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("ZALO_USER_DATA") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs_home().join(".config"));
    for name in ["ZaloData", "Zalo", "Zalux"] {
        let cand = base.join(name);
        if cand.is_dir() {
            return cand;
        }
    }
    base.join("ZaloData")
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

// ---------------------------------------------------------------------------
// Danh sách / đặt tên file (pure)
// ---------------------------------------------------------------------------

/// Tên file âm thanh an toàn: không path, không ký tự lạ, đuôi mp3/wav/ogg
/// (giống `safeMp3` + mở rộng cho WAV nội bộ).
pub fn is_safe_sound_name(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 128
        || name.starts_with('.')
        || Path::new(name)
            .file_name()
            .map(|s| s != name)
            .unwrap_or(true)
    {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    let ext_ok = ["mp3", "wav", "ogg"]
        .iter()
        .any(|e| lower.ends_with(&format!(".{e}")));
    let chars_ok = name
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | ' '));
    ext_ok && chars_ok
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoundItem {
    pub file: String,
    pub name: String,
}

/// Tên hiển thị tiếng Việt tinh gọn cho bộ âm thanh Mixkit đi kèm Zalux Studio.
pub fn pretty_sound_name(file: &str, prefix: &str) -> String {
    match file {
        "ringtone-classic.mp3" => "Điện thoại văn phòng".into(),
        "ringtone-old.mp3" => "Điện thoại cổ điển".into(),
        "ringtone-marimba.mp3" => "Marimba".into(),
        "ringtone-marimba-waiting.mp3" => "Marimba chờ".into(),
        "ringtone-hold.mp3" => "Chờ máy".into(),
        "ringtone-waiting.mp3" => "Nhạc chờ".into(),
        "ringtone-urgent.mp3" => "Khẩn cấp".into(),
        "ringtone-futuristic.mp3" => "Tương lai".into(),
        "ringtone-spell.mp3" => "Phép thuật".into(),
        "ringtone-toy.mp3" => "Chuông vui nhộn".into(),
        "ringtone-vintage.mp3" => "Cổ điển nhẹ".into(),
        "noti-bells.mp3" => "Chuông gió".into(),
        "noti-bubble.mp3" => "Bong bóng".into(),
        "noti-chime.mp3" => "Chuông thanh".into(),
        "noti-confirm.mp3" => "Xác nhận".into(),
        "noti-digital.mp3" => "Kỹ thuật số".into(),
        "noti-doorbell.mp3" => "Chuông cửa".into(),
        "noti-elevator.mp3" => "Thang máy".into(),
        "noti-flute.mp3" => "Tiếng sáo".into(),
        "noti-interface.mp3" => "Giao diện".into(),
        "noti-longpop.mp3" => "Bật nhẹ".into(),
        "noti-magic.mp3" => "Lung linh".into(),
        "noti-pop.mp3" => "Pop ngắn".into(),
        "noti-positive.mp3" => "Tích cực".into(),
        "noti-scifi.mp3" => "Khoa học viễn tưởng".into(),
        "noti-default.wav" => "Mặc định (Ding)".into(),
        _ => Path::new(file.strip_prefix(prefix).unwrap_or(file))
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| file.to_string())
            .replace(['_', '-'], " ")
            .trim()
            .to_string(),
    }
}

/// Liệt kê `prefix-*.{mp3,wav,ogg}` — sort theo tên. Pure: nhận `entries`
/// đã đọc từ fs để test độc lập với disk.
pub fn list_by_prefix(entries: &[String], prefix: &str) -> Vec<SoundItem> {
    let mut items: Vec<SoundItem> = entries
        .iter()
        .filter(|f| is_safe_sound_name(f) && f.starts_with(prefix))
        .map(|f| SoundItem {
            name: pretty_sound_name(f, prefix),
            file: f.clone(),
        })
        .collect();
    items.sort_by(|a, b| a.file.cmp(&b.file));
    items
}

pub(crate) fn list_dir_names(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// File phát cho notification: setting → mọi `noti-*` trong dir →
/// placeholder → None.
pub fn resolve_notification_sound(dir: &Path, cfg: &ShellSettings) -> Option<PathBuf> {
    let pick = |name: &str| -> Option<PathBuf> {
        let p = dir.join(name);
        (p.is_file()).then_some(p)
    };
    if let Some(p) = pick(&cfg.noti_sound) {
        return Some(p);
    }
    if let Some(item) = list_by_prefix(&list_dir_names(dir), "noti-")
        .into_iter()
        .find(|i| i.file != PLACEHOLDER_FILE)
    {
        return Some(dir.join(item.file));
    }
    pick(PLACEHOLDER_FILE)
}

// ---------------------------------------------------------------------------
// Placeholder WAV (pure — sinh PCM tổng hợp, không phải asset Zalo)
// ---------------------------------------------------------------------------

/// WAV 44.1 kHz mono 16-bit: hai nốt E6→A6 có envelope, ~0.6 s. Hoàn toàn
/// tổng hợp từ code (documented placeholder thay ringtone độc quyền).
pub fn placeholder_wav() -> Vec<u8> {
    const RATE: u32 = 44_100;
    fn pcm16(t: f32, freq: f32, gain: f32) -> i16 {
        // envelope: attack nhanh, decay mũ — gần "ding" chuông cửa
        let env = (t * 80.0).min(1.0) * (-t * 3.2).exp();
        let s = (t * freq * std::f32::consts::TAU).sin() * 0.82
            + (t * freq * 2.0 * std::f32::consts::TAU).sin() * 0.18;
        (s * env * gain * i16::MAX as f32).clamp(i16::MIN as f32, i16::MAX as f32) as i16
    }
    let mut samples: Vec<i16> = Vec::with_capacity((RATE as f32 * 0.6) as usize);
    // nốt 1: 0…0.22 s @1318.5 Hz (E6), nốt 2: 0.18…0.6 s @880 Hz (A6) overlap
    // nhẹ → hai âm "tinh tang".
    for i in 0..(RATE as f32 * 0.6) as usize {
        let t = i as f32 / RATE as f32;
        let v = if t < 0.22 {
            pcm16(t, 1318.51, 0.55)
        } else {
            pcm16(t - 0.18, 880.0, 0.6)
        };
        samples.push(v);
    }
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

// ---------------------------------------------------------------------------
// Đồng bộ cấu hình nhạc chuông trong `za-setup.json`
// ---------------------------------------------------------------------------

/// Đọc `za-setup.json` từ config dir; thiếu/hỏng → object rỗng.
// API cho UI/settings ở slice sau — chưa có call-site trong binary.
#[allow(dead_code)]
pub fn load_setup(cfg_dir: &Path) -> Value {
    fs::read_to_string(cfg_dir.join("za-setup.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| Value::Object(Default::default()))
}

/// Ghi key vào `za-setup.json` (merge, giữ key khác — quickReply/camera…);
/// value `None` = xoá key. Trả về config sau merge.
// API cho UI/settings ở slice sau — chưa có call-site trong binary.
#[allow(dead_code)]
pub fn update_setup_key(cfg_dir: &Path, key: &str, value: Option<&str>) -> Value {
    let mut cfg = load_setup(cfg_dir);
    let obj = cfg.as_object_mut().expect("load_setup luôn trả về object");
    match value {
        Some(v) => obj.insert(key.to_string(), Value::String(v.to_string())),
        None => obj.remove(key),
    };
    let path = cfg_dir.join("za-setup.json");
    let _ = fs::create_dir_all(cfg_dir);
    if let Ok(json) = serde_json::to_string_pretty(&cfg) {
        let tmp = format!("{}.tmp", path.display());
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
    cfg
}

/// giống `updateAdvancedSettingsRingtone`: chọn ringtone → ghi cả `za-setup.json`
/// (tên tệp để bộ phát âm thanh tra cứu trong thư mục sounds) lẫn `advanced-settings.json`
/// (`sounds.ringtone` = đường dẫn tuyệt đối, cho consumer cũ).
// API cho UI/settings ở slice sau — chưa có call-site trong binary.
#[allow(dead_code)]
pub fn set_ringtone(file: &str) -> Result<(), String> {
    if file.is_empty() {
        // mặc định: xóa key → engine dùng ringtone gốc của nó
        update_setup_key(&call_engine_config_dir(), "ringtone", None);
        return Ok(());
    }
    if !is_safe_sound_name(file) || !file.ends_with(".mp3") {
        return Err("Tên file ringtone không hợp lệ".into());
    }
    let src = sounds_dir().join(file);
    if !src.is_file() {
        return Err("Không tìm thấy file âm thanh".into());
    }
    update_setup_key(&call_engine_config_dir(), "ringtone", Some(file));
    Ok(())
}

/// Hook settings thay đổi: mirror ringtone hiện hành của ShellSettings sang
/// `za-setup.json` ở chế độ best-effort.
// API cho UI/settings ở slice sau — chưa có call-site trong binary.
#[allow(dead_code)]
pub(crate) fn sync_ringtone_setting(ringtone: &str) {
    let _ = set_ringtone(ringtone);
}

/// Gọi khi cài đặt noti_sound đổi: persist tên file đã sanitize.
// API cho UI/settings ở slice sau — chưa có call-site trong binary.
#[allow(dead_code)]
pub(crate) fn sync_noti_setting(file: &str) {
    // giữ nhất quán sanitize với ShellSettings::merged_with_patch
    let clean = sanitize_file_name(file);
    window_state::update_settings(&serde_json::json!({ "noti_sound": clean }));
}

// ---------------------------------------------------------------------------
// Playback
// ---------------------------------------------------------------------------

/// Thứ tự player được thử; pure fn nhận bộ dò tồn tại executable.
/// Ưu tiên GStreamer CLI (đúng hướng "gstreamer playback nếu khả thi"),
/// rồi PipeWire/Pulse native, ALSA, và các fallback decode-đa-dịnh-dạng.
pub fn choose_player<P>(has: P, is_wav: bool) -> Option<&'static str>
where
    P: Fn(&str) -> bool,
{
    let candidates: &[&str] = if is_wav {
        &[
            "afplay",
            "gst-play-1.0",
            "pw-play",
            "paplay",
            "aplay",
            "ffplay",
            "mpv",
            "cvlc",
        ]
    } else {
        // mp3/ogg: paplay/aplay không decode được định dạng → bỏ qua
        &["afplay", "gst-play-1.0", "pw-play", "ffplay", "mpg123", "mpv", "cvlc"]
    };
    candidates.iter().copied().find(|c| has(c))
}

/// Player hỗ trợ trực tiếp định dạng nén voice (`.aac`, `.m4a`, `.opus`, `.ogg`, `.amr`).
/// Bỏ `pw-play` (libsndfile không giải mã AAC/M4A), `mpg123` (chỉ MP3) và không ưu tiên
/// `gst-play-1.0` trước `ffplay`/`mpv` vì nhiều máy Linux thiếu `gst-libav`/AAC plugin.
pub fn choose_voice_player<P>(has: P) -> Option<&'static str>
where
    P: Fn(&str) -> bool,
{
    let candidates: &[&str] = &["afplay", "ffplay", "mpv", "cvlc"];
    candidates.iter().copied().find(|c| has(c))
}

/// Windows WinMM MCI (`winmm.dll`) chỉ giải mã ổn định `.wav` và `.mp3`;
/// các định dạng voice Zalo (`.aac`, `.m4a`, `.ogg`, `.opus`, `.amr`) cần chuyển sang WAV PCM qua `ffmpeg`.
pub fn is_mci_native_audio(file: &Path) -> bool {
    file.extension()
        .and_then(|e| e.to_str())
        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "wav" | "mp3"))
        .unwrap_or(false)
}

/// File âm thanh nén kiểu VoiceMessage cần decoder có AAC/Opus (`ffplay`/`mpv`/`afplay` hoặc `ffmpeg` → WAV).
pub fn is_compressed_voice_audio(file: &Path) -> bool {
    file.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "aac" | "m4a" | "ogg" | "opus" | "amr" | "3gp" | "webm" | "flac"
            )
        })
        .unwrap_or(false)
}

static VOICE_WAV_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Chuyển mã file âm thanh (vd `.aac`/`.m4a` voice Zalo) sang WAV PCM 16-bit tạm qua `ffmpeg`
/// để Windows WinMM MCI hoặc PipeWire/Pulse (`pw-play`/`paplay`/`aplay`) phát được 100% không phụ thuộc codec.
pub fn transcode_audio_to_temp_wav(file: &Path) -> Result<PathBuf, String> {
    let seq = VOICE_WAV_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!(
        "zalux-voice-{}-{seq}.wav",
        std::process::id()
    ));
    let mut cmd = std::process::Command::new(crate::app::video_player::resolve_media_bin("ffmpeg"));
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd
        .args([
            "-y",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-i",
        ])
        .arg(file)
        .args(["-vn", "-ar", "44100", "-ac", "1", "-f", "wav"])
        .arg(&tmp)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|e| format!("Không chạy được ffmpeg để phát tin nhắn thoại: {e}"))?;
    if !out.status.success() {
        let _ = fs::remove_file(&tmp);
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            "Không giải mã được âm thanh tin nhắn thoại".to_string()
        } else {
            format!("Lỗi giải mã âm thanh: {stderr}")
        });
    }
    Ok(tmp)
}

/// Args của từng player (khớp theo binary do `choose_player` trả về).
fn player_args(player: &str, file: &Path) -> Vec<String> {
    let path = file.display().to_string();
    match player {
        "gst-play-1.0" => vec!["--quiet".into(), "--no-interactive".into(), path],
        "pw-play" => vec![path],
        "paplay" => vec![path],
        "aplay" => vec![path],
        "ffplay" => vec![
            "-nodisp".into(),
            "-autoexit".into(),
            "-loglevel".into(),
            "quiet".into(),
            path,
        ],
        "mpg123" => vec!["-q".into(), path],
        "mpv" => vec!["--no-video".into(), "--really-quiet".into(), path],
        "cvlc" => vec!["--play-and-exit".into(), "--quiet".into(), path],
        _ => vec![path],
    }
}

static PREVIEW_CHILD: std::sync::OnceLock<std::sync::Mutex<Option<std::process::Child>>> =
    std::sync::OnceLock::new();
static PREVIEW_TMP_WAV: std::sync::OnceLock<std::sync::Mutex<Option<PathBuf>>> =
    std::sync::OnceLock::new();
static PREVIEW_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(target_os = "windows")]
static PREVIEW_ACTIVE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(target_os = "windows")]
static MCI_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static RING_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static RING_CHILD: std::sync::OnceLock<std::sync::Mutex<Option<std::process::Child>>> =
    std::sync::OnceLock::new();

#[cfg(target_os = "windows")]
mod win_audio {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::Duration;

    use super::MCI_SEQ;

    #[link(name = "winmm")]
    extern "system" {
        fn mciSendStringW(
            lpsz_command: *const u16,
            lpsz_return_string: *mut u16,
            cch_return: u32,
            hwnd_callback: *mut core::ffi::c_void,
        ) -> u32;
    }

    fn mci_send(cmd: &str) -> (u32, String) {
        let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
        let mut buf = [0u16; 128];
        let rc = unsafe {
            mciSendStringW(
                wide.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                core::ptr::null_mut(),
            )
        };
        let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let text = String::from_utf16_lossy(&buf[..nul]);
        (rc, text)
    }

    fn sanitize_mci_path(file: &Path) -> String {
        file.to_string_lossy().replace('"', "")
    }

    /// Phát tệp MP3/WAV bằng Windows Multimedia MCI (`winmm.dll`) — 0 cửa sổ CMD, 0 công cụ ngoài.
    /// Chạy mở + phát + theo dõi + đóng trên cùng một luồng để bảo đảm an toàn MCI thread-affinity.
    pub fn play_blocking_until(file: &Path, should_continue: impl Fn() -> bool) -> bool {
        let alias = format!("zalux_snd_{}", MCI_SEQ.fetch_add(1, Ordering::Relaxed));
        let path = sanitize_mci_path(file);
        let open_cmd = format!("open \"{path}\" type mpegvideo alias {alias}");
        if mci_send(&open_cmd).0 != 0 {
            let fallback_open = format!("open \"{path}\" alias {alias}");
            if mci_send(&fallback_open).0 != 0 {
                return false;
            }
        }
        let play_cmd = format!("play {alias}");
        if mci_send(&play_cmd).0 != 0 {
            let _ = mci_send(&format!("close {alias}"));
            return false;
        }
        let status_cmd = format!("status {alias} mode");
        loop {
            if !should_continue() {
                let _ = mci_send(&format!("stop {alias}"));
                break;
            }
            let (rc, mode) = mci_send(&status_cmd);
            if rc != 0 || !mode.trim().eq_ignore_ascii_case("playing") {
                break;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        let _ = mci_send(&format!("close {alias}"));
        true
    }

    pub fn play_oneshot_async(file: std::path::PathBuf) {
        let _ = std::thread::Builder::new()
            .name("zalux-win-sound".into())
            .spawn(move || {
                let start = std::time::Instant::now();
                let _ = play_blocking_until(&file, || start.elapsed() < Duration::from_secs(12));
            });
    }

    pub fn play_preview_async(
        file: std::path::PathBuf,
        gen: u64,
        gen_cell: &'static AtomicU64,
        cleanup_after: bool,
    ) -> bool {
        std::thread::Builder::new()
            .name("zalux-win-preview".into())
            .spawn(move || {
                let ok = play_blocking_until(&file, || gen_cell.load(Ordering::SeqCst) == gen);
                if !ok && !cleanup_after && gen_cell.load(Ordering::SeqCst) == gen {
                    if let Ok(wav) = super::transcode_audio_to_temp_wav(&file) {
                        let _ =
                            play_blocking_until(&wav, || gen_cell.load(Ordering::SeqCst) == gen);
                        let _ = std::fs::remove_file(&wav);
                    }
                }
                if cleanup_after {
                    let _ = std::fs::remove_file(&file);
                }
                let _ = super::PREVIEW_ACTIVE_GEN.compare_exchange(
                    gen,
                    0,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
            })
            .is_ok()
    }

    pub fn run_ringtone_loop(file: std::path::PathBuf, active: &'static AtomicBool) {
        while active.load(Ordering::SeqCst) {
            if !play_blocking_until(&file, || active.load(Ordering::SeqCst)) {
                break;
            }
            for _ in 0..8 {
                if !active.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

#[allow(dead_code)]
fn spawn_player_with_name(player: &str, file: &Path) -> Option<std::process::Child> {
    let mut cmd = std::process::Command::new(player);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.args(player_args(player, file))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd.spawn().ok()
}

#[allow(dead_code)]
fn spawn_player(file: &Path) -> Option<std::process::Child> {
    let is_wav = file
        .extension()
        .map(|e| e.eq_ignore_ascii_case("wav"))
        .unwrap_or(false);
    let player = choose_player(which, is_wav)?;
    spawn_player_with_name(player, file)
}

/// Dừng bản nghe thử đang phát (nếu có).
pub fn stop_preview() {
    PREVIEW_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    #[cfg(target_os = "windows")]
    {
        PREVIEW_ACTIVE_GEN.store(0, std::sync::atomic::Ordering::SeqCst);
    }
    if let Ok(mut g) = PREVIEW_CHILD
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
    {
        if let Some(mut c) = g.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
    if let Ok(mut g) = PREVIEW_TMP_WAV
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
    {
        if let Some(tmp) = g.take() {
            let _ = fs::remove_file(tmp);
        }
    }
}

pub fn preview_generation() -> u64 {
    PREVIEW_GEN.load(std::sync::atomic::Ordering::SeqCst)
}

/// Trạng thái tiến trình phát hiện tại (không chờ tiến trình kết thúc).
pub fn preview_is_playing() -> bool {
    #[cfg(target_os = "windows")]
    {
        PREVIEW_ACTIVE_GEN.load(std::sync::atomic::Ordering::SeqCst) != 0
    }
    #[cfg(not(target_os = "windows"))]
    {
        let Ok(mut child) = PREVIEW_CHILD
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
        else {
            return false;
        };
        if child
            .as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
        {
            return true;
        }
        child.take();
        drop(child);
        if let Ok(mut g) = PREVIEW_TMP_WAV
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
        {
            if let Some(tmp) = g.take() {
                let _ = fs::remove_file(tmp);
            }
        }
        false
    }
}

/// Phát file âm thanh / tin nhắn thoại (nên gọi trên luồng nền vì có thể giải mã AAC/M4A qua `ffmpeg`).
/// Trả về `Ok(playback_gen)` khi tiến trình phát đã chạy, hoặc `Err` nếu không giải mã / không có trình phát hợp lệ.
pub fn play_preview_checked(file: &Path) -> Result<u64, String> {
    stop_preview();
    #[cfg(target_os = "windows")]
    {
        let (target, cleanup) = if is_mci_native_audio(file) {
            (file.to_path_buf(), false)
        } else {
            (transcode_audio_to_temp_wav(file)?, true)
        };
        let gen = PREVIEW_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        PREVIEW_ACTIVE_GEN.store(gen, std::sync::atomic::Ordering::SeqCst);
        let started = win_audio::play_preview_async(target.clone(), gen, &PREVIEW_GEN, cleanup);
        if !started {
            PREVIEW_ACTIVE_GEN.store(0, std::sync::atomic::Ordering::SeqCst);
            if cleanup {
                let _ = fs::remove_file(&target);
            }
            return Err("Không mở được trình phát âm thanh trên hệ thống".into());
        }
        return Ok(gen);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let store_child = |mut child: std::process::Child, wav: Option<PathBuf>| -> Result<u64, String> {
            let gen = PREVIEW_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if let Some(tmp) = wav {
                if let Ok(mut g) = PREVIEW_TMP_WAV
                    .get_or_init(|| std::sync::Mutex::new(None))
                    .lock()
                {
                    *g = Some(tmp);
                }
            }
            if let Ok(mut g) = PREVIEW_CHILD
                .get_or_init(|| std::sync::Mutex::new(None))
                .lock()
            {
                *g = Some(child);
                return Ok(gen);
            }
            let _ = child.kill();
            let _ = child.wait();
            Err("Không lưu được trạng thái trình phát âm thanh".into())
        };
        if is_compressed_voice_audio(file) {
            if let Some(player) = choose_voice_player(which) {
                if let Some(child) = spawn_player_with_name(player, file) {
                    return store_child(child, None);
                }
            }
            // Không có ffplay/mpv/afplay/cvlc → giải mã sang WAV PCM qua ffmpeg rồi phát bằng pw-play/paplay/aplay.
            let wav = transcode_audio_to_temp_wav(file)?;
            let Some(child) = spawn_player(&wav) else {
                let _ = fs::remove_file(&wav);
                return Err(
                    "Không tìm thấy trình phát âm thanh (ffplay, mpv, pw-play hoặc paplay)".into(),
                );
            };
            return store_child(child, Some(wav));
        }
        if let Some(child) = spawn_player(file) {
            return store_child(child, None);
        }
        let wav = transcode_audio_to_temp_wav(file)?;
        let Some(child) = spawn_player(&wav) else {
            let _ = fs::remove_file(&wav);
            return Err("Không tìm thấy trình phát âm thanh trên hệ thống".into());
        };
        store_child(child, Some(wav))
    }
}

/// Nghe thử âm thanh trong Zalux Studio (tự ngắt bản đang phát trước đó).
pub fn play_preview(file: &Path) -> bool {
    play_preview_checked(file).is_ok()
}

/// Tìm file nhạc chuông đang chọn (hoặc ringtone-marimba mặc định / placeholder).
pub fn resolve_ringtone_sound(dir: &Path, cfg: &ShellSettings) -> Option<PathBuf> {
    let pick = |name: &str| -> Option<PathBuf> {
        let p = dir.join(name);
        (p.is_file()).then_some(p)
    };
    if !cfg.ringtone.is_empty() {
        if let Some(p) = pick(&cfg.ringtone) {
            return Some(p);
        }
    }
    if let Some(p) = pick("ringtone-marimba.mp3") {
        return Some(p);
    }
    if let Some(item) = list_by_prefix(&list_dir_names(dir), "ringtone-").into_iter().next() {
        return Some(dir.join(item.file));
    }
    pick(PLACEHOLDER_FILE)
}

/// Bắt đầu đổ chuông lặp lại khi có cuộc gọi đến (tự dừng khi gọi `stop_ringtone_loop`).
pub fn start_ringtone_loop() {
    start_ring_loop(resolve_ringtone_sound);
}

pub fn start_ringback_loop() {
    stop_ringtone_loop();
    start_ring_loop(resolve_ringback_sound);
}

fn resolve_ringback_sound(dir: &Path, cfg: &ShellSettings) -> Option<PathBuf> {
    let waiting = dir.join("ringtone-waiting.mp3");
    if waiting.is_file() {
        return Some(waiting);
    }
    resolve_ringtone_sound(dir, cfg)
}

fn start_ring_loop(resolve: fn(&Path, &ShellSettings) -> Option<PathBuf>) {
    use std::sync::atomic::Ordering;
    let cfg = window_state::settings();
    if !cfg.sound {
        return;
    }
    if RING_ACTIVE.swap(true, Ordering::SeqCst) {
        return; // đã đang đổ chuông
    }
    let dir = sounds_dir();
    let Some(file) = resolve(&dir, &cfg) else {
        RING_ACTIVE.store(false, Ordering::SeqCst);
        return;
    };
    std::thread::spawn(move || {
        #[cfg(target_os = "windows")]
        {
            win_audio::run_ringtone_loop(file, &RING_ACTIVE);
            return;
        }
        #[cfg(not(target_os = "windows"))]
        while RING_ACTIVE.load(Ordering::SeqCst) {
            let Some(child) = spawn_player(&file) else {
                break;
            };
            let cell = RING_CHILD.get_or_init(|| std::sync::Mutex::new(None));
            if let Ok(mut g) = cell.lock() {
                *g = Some(child);
            }
            // Chờ phát xong 1 lượt (poll nhẹ để ngắt tức thì khi người dùng nghe/từ chối).
            loop {
                if !RING_ACTIVE.load(Ordering::SeqCst) {
                    if let Ok(mut g) = cell.lock() {
                        if let Some(mut c) = g.take() {
                            let _ = c.kill();
                            let _ = c.wait();
                        }
                    }
                    return;
                }
                let finished = if let Ok(mut g) = cell.lock() {
                    match g.as_mut() {
                        Some(c) => matches!(c.try_wait(), Ok(Some(_)) | Err(_)),
                        None => true,
                    }
                } else {
                    true
                };
                if finished {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(120));
            }
            // Nghỉ ngắn giữa 2 hồi chuông.
            for _ in 0..8 {
                if !RING_ACTIVE.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    });
}

/// Dừng đổ chuông cuộc gọi đến ngay lập tức.
pub fn stop_ringtone_loop() {
    use std::sync::atomic::Ordering;
    RING_ACTIVE.store(false, Ordering::SeqCst);
    if let Ok(mut g) = RING_CHILD.get_or_init(|| std::sync::Mutex::new(None)).lock() {
        if let Some(mut c) = g.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Bộ âm thanh Mixkit (giấy phép Mixkit Free License) đi kèm Zalux Studio.
const BUNDLED_SOUNDS: &[(&str, &[u8])] = &[
    ("noti-bells.mp3", include_bytes!("../../assets/sounds/noti-bells.mp3")),
    ("noti-bubble.mp3", include_bytes!("../../assets/sounds/noti-bubble.mp3")),
    ("noti-chime.mp3", include_bytes!("../../assets/sounds/noti-chime.mp3")),
    ("noti-confirm.mp3", include_bytes!("../../assets/sounds/noti-confirm.mp3")),
    ("noti-digital.mp3", include_bytes!("../../assets/sounds/noti-digital.mp3")),
    ("noti-doorbell.mp3", include_bytes!("../../assets/sounds/noti-doorbell.mp3")),
    ("noti-elevator.mp3", include_bytes!("../../assets/sounds/noti-elevator.mp3")),
    ("noti-flute.mp3", include_bytes!("../../assets/sounds/noti-flute.mp3")),
    ("noti-interface.mp3", include_bytes!("../../assets/sounds/noti-interface.mp3")),
    ("noti-longpop.mp3", include_bytes!("../../assets/sounds/noti-longpop.mp3")),
    ("noti-magic.mp3", include_bytes!("../../assets/sounds/noti-magic.mp3")),
    ("noti-pop.mp3", include_bytes!("../../assets/sounds/noti-pop.mp3")),
    ("noti-positive.mp3", include_bytes!("../../assets/sounds/noti-positive.mp3")),
    ("noti-scifi.mp3", include_bytes!("../../assets/sounds/noti-scifi.mp3")),
    ("ringtone-classic.mp3", include_bytes!("../../assets/sounds/ringtone-classic.mp3")),
    ("ringtone-futuristic.mp3", include_bytes!("../../assets/sounds/ringtone-futuristic.mp3")),
    ("ringtone-hold.mp3", include_bytes!("../../assets/sounds/ringtone-hold.mp3")),
    ("ringtone-marimba.mp3", include_bytes!("../../assets/sounds/ringtone-marimba.mp3")),
    ("ringtone-marimba-waiting.mp3", include_bytes!("../../assets/sounds/ringtone-marimba-waiting.mp3")),
    ("ringtone-old.mp3", include_bytes!("../../assets/sounds/ringtone-old.mp3")),
    ("ringtone-spell.mp3", include_bytes!("../../assets/sounds/ringtone-spell.mp3")),
    ("ringtone-toy.mp3", include_bytes!("../../assets/sounds/ringtone-toy.mp3")),
    ("ringtone-urgent.mp3", include_bytes!("../../assets/sounds/ringtone-urgent.mp3")),
    ("ringtone-vintage.mp3", include_bytes!("../../assets/sounds/ringtone-vintage.mp3")),
    ("ringtone-waiting.mp3", include_bytes!("../../assets/sounds/ringtone-waiting.mp3")),
];

fn which_in_dirs<I>(dirs: I, name: &str, windows_exe: bool) -> bool
where
    I: IntoIterator<Item = PathBuf>,
{
    dirs.into_iter().any(|dir| {
        if dir.join(name).is_file() {
            return true;
        }
        if windows_exe && !name.to_ascii_lowercase().ends_with(".exe") {
            return dir.join(format!("{name}.exe")).is_file();
        }
        false
    })
}

fn which(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    which_in_dirs(std::env::split_paths(&path), name, cfg!(target_os = "windows"))
}

/// Phát file âm (best-effort, non-blocking — spawn detached).
pub fn play(file: &Path) {
    #[cfg(target_os = "windows")]
    {
        win_audio::play_oneshot_async(file.to_path_buf());
        return;
    }
    #[cfg(not(target_os = "windows"))]
    {
        let is_wav = file
            .extension()
            .map(|e| e.eq_ignore_ascii_case("wav"))
            .unwrap_or(false);
        let Some(player) = choose_player(which, is_wav) else {
            debug!("[shell] không có audio player nào — bỏ qua sound");
            return;
        };
        let mut cmd = std::process::Command::new(player);
        cmd.args(player_args(player, file))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if cmd.spawn().is_err() {
            debug!("[shell] spawn {player} thất bại — bỏ qua sound");
        }
    }
}

/// Điểm gọi cho notification: sound dir + settings → resolve file → play.
pub fn play_notification_sound() {
    let dir = sounds_dir();
    let cfg = window_state::settings();
    if let Some(file) = resolve_notification_sound(&dir, &cfg) {
        play(&file);
    }
}

/// Khởi tạo sounds dir: mkdir + giải nén bộ âm thanh Mixkit đi kèm + placeholder wav.
pub fn prepare(dir: &Path) {
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let ph = dir.join(PLACEHOLDER_FILE);
    if !ph.is_file() {
        let _ = fs::write(&ph, placeholder_wav());
    }
    for (name, bytes) in BUNDLED_SOUNDS {
        let p = dir.join(name);
        if !p.is_file() {
            let _ = fs::write(&p, bytes);
        }
    }
    let readme = dir.join("README.txt");
    if !readme.is_file() {
        let _ = fs::write(&readme, PLACEHOLDER_README);
    }
}

pub const PLACEHOLDER_README: &str = "\
Zalux sounds
============
Thả các file âm thanh vào thư mục này (tên không dấu cách đặc biệt, chỉ
a-z 0-9 . _ - space, tối đa 128 ký tự):

  noti-<ten>.mp3|wav|ogg      -> danh sách âm thông báo (cài đặt > Thông báo)
  ringtone-<ten>.mp3          -> danh sách ringtone cho cuộc gọi đến
                                 (zcall-engine đọc za-setup.json -> key `ringtone`)

noti-default.wav là âm \"ding\" tổng hợp bằng code (placeholder, không phải
asset của Zalo). Zalo không cho phép phân phối ringtone độc quyền kèm app,
nên repo này không chứa asset nào khác; muốn dùng bản gốc, chép tay vào
đây theo cấu trúc thư mục sounds của app Zalo trên máy.
";

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "zalux-shell-snd-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn safe_name_rules() {
        assert!(is_safe_sound_name("noti-a.mp3"));
        assert!(is_safe_sound_name("ringtone my song.wav"));
        assert!(is_safe_sound_name("x.ogg"));
        assert!(!is_safe_sound_name("sub/dir/x.mp3"));
        assert!(!is_safe_sound_name("/abs/x.mp3"));
        assert!(!is_safe_sound_name("hidden.mp3x"));
        assert!(!is_safe_sound_name(".mp3"));
        assert!(!is_safe_sound_name("evil;rm.mp3"));
        assert!(!is_safe_sound_name("script.sh"));
        assert!(!is_safe_sound_name(""));
    }

    #[test]
    fn list_by_prefix_filters_and_renames() {
        let entries = vec![
            "noti-chuong cua.mp3".to_string(),
            "noti-x_giản_dị.wav".to_string(),
            "ringtone-zalo.mp3".to_string(),
            "noti-bad;name.mp3".to_string(),
            "README.txt".to_string(),
            "noti.ogg".to_string(),
        ];
        let got = list_by_prefix(&entries, "noti-");
        assert_eq!(got.len(), 2, "chỉ file an toàn đúng prefix: {got:?}");
        assert_eq!(got[0].file, "noti-chuong cua.mp3");
        assert_eq!(got[0].name, "chuong cua");
        assert_eq!(got[1].name, "x giản dị", "underscore → space");
    }

    #[test]
    fn placeholder_wav_is_valid_riff() {
        let wav = placeholder_wav();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        let riff_len = u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize;
        assert_eq!(riff_len + 8, wav.len());
        let fmt_len = u32::from_le_bytes(wav[16..20].try_into().unwrap());
        assert_eq!(fmt_len, 16);
        let channels = u16::from_le_bytes(wav[22..24].try_into().unwrap());
        let rate = u32::from_le_bytes(wav[24..28].try_into().unwrap());
        let bits = u16::from_le_bytes(wav[34..36].try_into().unwrap());
        assert_eq!((channels, rate, bits), (1, 44100, 16));
        assert_eq!(&wav[36..40], b"data");
        let data_len = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
        assert_eq!(44 + data_len, wav.len());
        assert_eq!(rate, 44100);
        // ~0.6 s mono 16-bit
        let dur_ms = data_len as f64 / (rate as f64 * 2.0) * 1000.0;
        assert!((350.0..1000.0).contains(&dur_ms), "dur={dur_ms}");
    }

    #[test]
    fn placeholder_has_audio_energy() {
        let wav = placeholder_wav();
        let samples: Vec<i16> = wav[44..]
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(peak > 4000, "placeholder câm? peak={peak}");
    }

    #[test]
    fn prepare_creates_dir_placeholder_readme() {
        let dir = temp_dir("prep");
        prepare(&dir);
        assert!(dir.join(PLACEHOLDER_FILE).is_file());
        assert!(dir.join("README.txt").is_file());
        // idempotent: không ghi đè placeholder user đã tự sửa
        fs::write(dir.join(PLACEHOLDER_FILE), b"custom").unwrap();
        prepare(&dir);
        assert_eq!(fs::read(dir.join(PLACEHOLDER_FILE)).unwrap(), b"custom");
        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn preview_stops_when_player_exits() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        child.wait().unwrap();
        *PREVIEW_CHILD
            .get_or_init(|| std::sync::Mutex::new(None))
            .lock()
            .unwrap() = Some(child);
        assert!(!preview_is_playing());
    }

    #[test]
    fn resolve_notification_prefers_setting_then_user_files_then_default() {
        let dir = temp_dir("res");
        let mut cfg = ShellSettings::default();
        // rỗng → None khi chưa có gì
        assert_eq!(resolve_notification_sound(&dir, &cfg), None);
        prepare(&dir);
        // prepare() giải nén đủ bộ Mixkit (noti-bells.mp3 đầu bảng chữ cái)
        assert_eq!(
            resolve_notification_sound(&dir, &cfg),
            Some(dir.join("noti-bells.mp3"))
        );
        // user thêm noti-aaa.mp3 (đầu bảng) → ưu tiên hơn noti-bells
        fs::write(dir.join("noti-aaa.mp3"), b"x").unwrap();
        assert_eq!(
            resolve_notification_sound(&dir, &cfg),
            Some(dir.join("noti-aaa.mp3"))
        );
        // setting trỏ thẳng file → ưu tiên nhất
        cfg.noti_sound = "noti-custom.mp3".into();
        fs::write(dir.join("noti-custom.mp3"), b"x").unwrap();
        assert_eq!(
            resolve_notification_sound(&dir, &cfg),
            Some(dir.join("noti-custom.mp3"))
        );
        // setting trỏ file mất → rơi về noti-aaa, không crash
        cfg.noti_sound = "gone.mp3".into();
        assert_eq!(
            resolve_notification_sound(&dir, &cfg),
            Some(dir.join("noti-aaa.mp3"))
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn za_setup_update_merges_and_removes() {
        let dir = temp_dir("setup");
        fs::write(
            dir.join("za-setup.json"),
            r#"{"ringtone":"old.mp3","quickReply":{"enabled":true,"items":["ok"]}}"#,
        )
        .unwrap();
        update_setup_key(&dir, "ringtone", Some("new.mp3"));
        let cfg = load_setup(&dir);
        assert_eq!(cfg["ringtone"], "new.mp3");
        // các khoá cấu hình khác giữ nguyên vẹn
        assert!(cfg["quickReply"].is_object());
        update_setup_key(&dir, "ringtone", None);
        assert!(load_setup(&dir).get("ringtone").is_none());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn set_ringtone_validates() {
        // set_ringtone chạm env global (sounds/config dir) — test riêng phần
        // validate tên qua API thuần:
        assert!(is_safe_sound_name("ringtone-a.mp3"));
        // ringtone cho engine chỉ nhận .mp3 (wav/ogg là noti-only)
        let r = set_ringtone("../evil.mp3");
        assert!(r.is_err());
        let r2 = set_ringtone("ringtone-a.wav");
        assert!(r2.is_err()); // ringtone engine chỉ nhận mp3
    }

    #[test]
    fn choose_player_order() {
        // chỉ có aplay → wav dùng aplay
        assert_eq!(choose_player(|n| n == "aplay", true), Some("aplay"));
        // gst ưu tiên cao nhất cho cả wav lẫn mp3
        assert_eq!(
            choose_player(|n| n == "gst-play-1.0" || n == "paplay", false),
            Some("gst-play-1.0")
        );
        // mp3: paplay/aplay không phù hợp — chỉ paplay tồn tại → không chọn
        // (paplay vẫn chơi được mp3 qua decode PulseAudio, cho phép chọn)
        assert_eq!(choose_player(|n| n == "paplay", false), None);
        // không có gì → None
        assert_eq!(choose_player(|_| false, true), None);
        // wav không có gst/pw nhưng có paplay → paplay
        assert_eq!(choose_player(|n| n == "paplay", true), Some("paplay"));
    }

    #[test]
    fn player_args_shape() {
        let p = Path::new("/x/noti.wav");
        assert_eq!(player_args("paplay", p), vec!["/x/noti.wav".to_string()]);
        let ff = player_args("ffplay", p);
        assert_eq!(ff[0], "-nodisp");
        assert!(ff.contains(&"-autoexit".to_string()));
        assert_eq!(*ff.last().unwrap(), "/x/noti.wav");
        let g = player_args("gst-play-1.0", p);
        assert_eq!(g[0], "--quiet");
        assert!(g.contains(&"--no-interactive".to_string()));
    }

    #[test]
    fn resolve_notification_sound_prefers_setting_then_custom_then_placeholder() {
        let dir = temp_dir("resolve");
        // Rỗng → không có gì (placeholder chưa ghi).
        assert!(resolve_notification_sound(&dir, &ShellSettings::default()).is_none());
        // Placeholder có sẵn → dùng placeholder.
        fs::write(dir.join(PLACEHOLDER_FILE), b"x").unwrap();
        let ph = resolve_notification_sound(&dir, &ShellSettings::default()).unwrap();
        assert_eq!(ph, dir.join(PLACEHOLDER_FILE));
        // Có noti-*.mp3 → ưu tiên custom hơn placeholder.
        fs::write(dir.join("noti-pop.mp3"), b"x").unwrap();
        let custom = resolve_notification_sound(&dir, &ShellSettings::default()).unwrap();
        assert_eq!(custom, dir.join("noti-pop.mp3"));
        // Setting chỉ định file có thật → ưu tiên cao nhất.
        let cfg = ShellSettings {
            noti_sound: "noti-chime.ogg".into(),
            ..Default::default()
        };
        fs::write(dir.join("noti-chime.ogg"), b"x").unwrap();
        let picked = resolve_notification_sound(&dir, &cfg).unwrap();
        assert_eq!(picked, dir.join("noti-chime.ogg"));
        // Setting chỉ file KHÔNG có trên disk → fallback custom đầu tiên
        // (list sorted theo tên file, bỏ placeholder).
        let cfg_missing = ShellSettings {
            noti_sound: "noti-404.mp3".into(),
            ..Default::default()
        };
        let fb = resolve_notification_sound(&dir, &cfg_missing).unwrap();
        assert_eq!(fb, dir.join("noti-chime.ogg"));
        // Bỏ qua file không an toàn (đuôi lạ): kết quả vẫn chọn custom đầu
        // tiên trong list sorted (noti-chime.ogg), không dính noti-evil.sh.
        fs::write(dir.join("noti-evil.sh"), b"x").unwrap();
        let still = resolve_notification_sound(&dir, &ShellSettings::default()).unwrap();
        assert_eq!(still, dir.join("noti-chime.ogg"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn which_in_dirs_supports_windows_exe_suffix() {
        let dir = temp_dir("which");
        fs::write(dir.join("ffplay.exe"), b"mz").unwrap();
        assert!(which_in_dirs(vec![dir.clone()], "ffplay", true));
        assert!(!which_in_dirs(vec![dir.clone()], "ffplay", false));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn voice_player_skips_pw_play_and_mci_flags_aac_for_transcode() {
        // pw-play không giải mã được .aac/.m4a → không được chọn cho voice nén.
        assert_eq!(choose_voice_player(|n| n == "pw-play" || n == "mpg123"), None);
        assert_eq!(
            choose_voice_player(|n| n == "pw-play" || n == "ffplay"),
            Some("ffplay")
        );
        assert_eq!(
            choose_voice_player(|n| n == "pw-play" || n == "mpv"),
            Some("mpv")
        );
        assert!(is_compressed_voice_audio(Path::new("voice-123.aac")));
        assert!(is_compressed_voice_audio(Path::new("voice-123.m4a")));
        assert!(!is_compressed_voice_audio(Path::new("noti.wav")));
        assert!(is_mci_native_audio(Path::new("noti.mp3")));
        assert!(is_mci_native_audio(Path::new("noti.wav")));
        assert!(!is_mci_native_audio(Path::new("voice-123.aac")));
    }

    #[test]
    fn ringback_prefers_the_waiting_tone_then_the_ringtone() {
        let dir = temp_dir("ringback");
        let cfg = ShellSettings::default();
        std::fs::write(dir.join("ringtone-marimba.mp3"), b"x").unwrap();
        assert_eq!(
            resolve_ringback_sound(&dir, &cfg),
            Some(dir.join("ringtone-marimba.mp3"))
        );
        std::fs::write(dir.join("ringtone-waiting.mp3"), b"x").unwrap();
        assert_eq!(
            resolve_ringback_sound(&dir, &cfg),
            Some(dir.join("ringtone-waiting.mp3"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
