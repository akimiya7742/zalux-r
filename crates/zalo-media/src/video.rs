//! Video: camera → H264 Annex-B (ffmpeg) và H264 → JPEG frames (ffmpeg).
//!
//! - Capture dùng `ffmpeg -f v4l2 ... -f h264 -`; mỗi NAL gửi kèm start code
//!   (Zalo dùng Annex-B trong RTP payload).
//! - Decode dùng `ffmpeg -f h264 -i - -f mjpeg -`; frame JPEG đẩy lên UI.

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum VideoError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Msg(String),
}

/// Tách H264 Annex-B thành NAL (giữ nguyên start code 3/4 byte).
#[derive(Default)]
pub struct AnnexBParser {
    buf: Vec<u8>,
}

fn start_positions(buf: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 2 < buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            let start = if i > 0 && buf[i - 1] == 0 { i - 1 } else { i };
            out.push(start);
            i = start + 3;
        } else {
            i += 1;
        }
    }
    out
}

impl AnnexBParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Thêm dữ liệu, trả các NAL đã hoàn chỉnh (mỗi NAL gồm start code + payload).
    pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(data);
        let starts = start_positions(&self.buf);
        let mut out = Vec::new();
        if starts.len() < 2 {
            // giới hạn buffer nếu ffmpeg không gửi start code (tránh OOM)
            if self.buf.len() > 8 * 1024 * 1024 {
                self.buf.clear();
            }
            return out;
        }
        let last = *starts.last().unwrap();
        let mut prev = starts[0];
        for &s in &starts[1..] {
            out.push(self.buf[prev..s].to_vec());
            prev = s;
        }
        self.buf.drain(..last);
        out
    }

    /// Flush NAL cuối khi stream kết thúc.
    pub fn flush(&mut self) -> Vec<Vec<u8>> {
        if self.buf.is_empty() {
            return Vec::new();
        }
        let out = vec![std::mem::take(&mut self.buf)];
        out
    }
}

/// Tìm đường dẫn thực thi `ffmpeg` / `ffprobe` (ưu tiên binary nằm cạnh `current_exe()`
/// cho bản Windows/macOS đóng gói kèm, sau đó mới fallback về `PATH` hệ thống).
pub fn resolve_media_tool(name: &str) -> std::path::PathBuf {
    #[cfg(target_os = "windows")]
    let file_name = if name.to_ascii_lowercase().ends_with(".exe") {
        name.to_string()
    } else {
        format!("{name}.exe")
    };
    #[cfg(not(target_os = "windows"))]
    let file_name = name.to_string();

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(&file_name);
            if sibling.is_file() {
                return sibling;
            }
            let in_bin = dir.join("bin").join(&file_name);
            if in_bin.is_file() {
                return in_bin;
            }
            #[cfg(target_os = "macos")]
            if let Some(contents_dir) = dir.parent() {
                let res_bin = contents_dir.join("Resources").join("bin").join(&file_name);
                if res_bin.is_file() {
                    return res_bin;
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let cand = dir.join(&file_name);
                if cand.is_file() {
                    return cand;
                }
            }
        }
        // GUI `.app` khởi chạy từ Finder/Spotlight trên macOS không kế thừa PATH của shell (Homebrew/MacPorts).
        for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"] {
            let cand = std::path::Path::new(dir).join(&file_name);
            if cand.is_file() {
                return cand;
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let cand = dir.join(&file_name);
                if cand.is_file() {
                    return cand;
                }
            }
        }
        // Fallback các vị trí cài đặt phổ biến trên Windows (WinGet / Chocolatey / Scoop / C:\ffmpeg)
        // phòng trường hợp tiến trình GUI khởi chạy từ shortcut chưa cập nhật PATH mới.
        let mut extra_dirs: Vec<std::path::PathBuf> = vec![
            std::path::PathBuf::from(r"C:\ProgramData\chocolatey\bin"),
            std::path::PathBuf::from(r"C:\ffmpeg\bin"),
        ];
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let local_p = std::path::PathBuf::from(local);
            extra_dirs.push(local_p.join(r"Microsoft\WinGet\Links"));
            let pkgs = local_p.join(r"Microsoft\WinGet\Packages");
            if let Ok(rd) = std::fs::read_dir(&pkgs) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if p.file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n.to_ascii_lowercase().contains("ffmpeg"))
                    {
                        if let Ok(sub) = std::fs::read_dir(&p) {
                            for s in sub.flatten() {
                                extra_dirs.push(s.path().join("bin"));
                            }
                        }
                        extra_dirs.push(p.join("bin"));
                    }
                }
            }
        }
        for dir in extra_dirs {
            let cand = dir.join(&file_name);
            if cand.is_file() {
                return cand;
            }
        }
    }
    std::path::PathBuf::from(name)
}

/// Đường dẫn `ffmpeg` ưu tiên cạnh binary hiện tại rồi fallback `PATH`.
pub fn ffmpeg_executable() -> std::path::PathBuf {
    resolve_media_tool("ffmpeg")
}

/// Ẩn cửa sổ CMD khi chạy tiến trình con `ffmpeg` trên Windows GUI (`windows_subsystem = "windows"`).
fn apply_no_window(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(0x0800_0000);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = cmd;
}

/// Sinh cặp tham số đầu vào camera + bộ lọc scale của `ffmpeg` tương thích từng OS:
/// - `linux`: `-f v4l2 -video_size WxH -i <dev>` (giữ nguyên hành vi V4L2 đã tinh chỉnh).
/// - `windows`: `-f dshow -rtbufsize 64M -i video=<name>` + scale/pad về `WxH` `yuv420p`
///   (không ép `-video_size` trên `dshow` vì webcam UVC Windows 720p/1080p-only sẽ từ chối `640x480`).
/// - `macos`: `-f avfoundation -framerate 30 -i <idx>:none` + scale/pad về `WxH` `yuv420p`.
pub fn camera_input_and_filter_args(
    os: &str,
    device: &str,
    width: u32,
    height: u32,
    realtime_pts: bool,
) -> (Vec<String>, Option<String>) {
    let scale_pad = format!(
        "scale={width}:{height}:force_original_aspect_ratio=decrease,\
pad={width}:{height}:(ow-iw)/2:(oh-ih)/2,format=yuv420p{}",
        if realtime_pts {
            ",setpts=PTS-STARTPTS"
        } else {
            ""
        }
    );
    match os {
        "windows" => {
            let clean = device.trim();
            let dshow_in = if clean.starts_with("video=") {
                clean.to_string()
            } else if clean.is_empty() || clean.starts_with("/dev/") {
                "video=Integrated Camera".to_string()
            } else {
                format!("video={clean}")
            };
            (
                vec![
                    "-f".into(),
                    "dshow".into(),
                    "-rtbufsize".into(),
                    "64M".into(),
                    "-i".into(),
                    dshow_in,
                ],
                Some(scale_pad),
            )
        }
        "macos" => {
            let clean = device.trim();
            let av_in = if clean.is_empty() || clean.starts_with("/dev/") {
                "0:none".to_string()
            } else if clean.contains(':') {
                clean.to_string()
            } else {
                format!("{clean}:none")
            };
            (
                vec![
                    "-f".into(),
                    "avfoundation".into(),
                    "-pixel_format".into(),
                    "nv12".into(),
                    "-framerate".into(),
                    "30".into(),
                    "-i".into(),
                    av_in,
                ],
                Some(scale_pad),
            )
        }
        _ => (
            vec![
                "-f".into(),
                "v4l2".into(),
                "-video_size".into(),
                format!("{width}x{height}"),
                "-i".into(),
                device.to_string(),
            ],
            if realtime_pts {
                Some("setpts=PTS-STARTPTS".into())
            } else {
                None
            },
        ),
    }
}

/// Bộ lọc màu webcam whitelist cứng: tầng ngoài chỉ chọn được biến thể này,
/// tuyệt đối không truyền chuỗi `-vf` tự do từ bên ngoài vào ffmpeg.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WebcamFilter {
    #[default]
    None,
    Bright,
    Warm,
    Cool,
    SoftSkin,
    Mono,
}

impl WebcamFilter {
    pub const ALL: &'static [Self] = &[
        Self::None,
        Self::Bright,
        Self::Warm,
        Self::Cool,
        Self::SoftSkin,
        Self::Mono,
    ];

    pub fn as_key(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Bright => "bright",
            Self::Warm => "warm",
            Self::Cool => "cool",
            Self::SoftSkin => "soft_skin",
            Self::Mono => "mono",
        }
    }

    /// Parse từ khoá đã lưu: case-insensitive, trim, mọi chuỗi lạ/injection
    /// (kể cả chuỗi chứa dấu phẩy/chấm phẩy của `-vf`) đều fallback `None`.
    pub fn from_key(key: &str) -> Self {
        match key.trim().to_ascii_lowercase().as_str() {
            "bright" => Self::Bright,
            "warm" => Self::Warm,
            "cool" => Self::Cool,
            "soft_skin" | "softskin" => Self::SoftSkin,
            "mono" => Self::Mono,
            _ => Self::None,
        }
    }

    pub fn ffmpeg_vf(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Bright => Some("eq=brightness=0.10:contrast=1.08:saturation=1.08"),
            Self::Warm => Some("colorbalance=rs=0.12:gs=0.04:bs=-0.10,eq=brightness=0.05"),
            Self::Cool => Some("colorbalance=rs=-0.08:bs=0.12,eq=contrast=1.10"),
            Self::SoftSkin => Some("hqdn3d=4:3:6:4.5,eq=brightness=0.06:saturation=1.05"),
            Self::Mono => Some("hue=s=0"),
        }
    }
}

/// Ghép chuỗi lọc cuối cho ffmpeg theo thứ tự: lọc gốc của OS (scale/pad…)
/// → `hflip` khi mirror → bộ lọc màu [`WebcamFilter`]. Trả `None` nếu rỗng.
pub fn build_webcam_vf(base_vf: Option<&str>, filter: WebcamFilter, mirror: bool) -> Option<String> {
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    if let Some(base) = base_vf.filter(|b| !b.trim().is_empty()) {
        parts.push(base);
    }
    if mirror {
        parts.push("hflip");
    }
    if let Some(vf) = filter.ffmpeg_vf() {
        parts.push(vf);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(","))
    }
}

/// Ghép chuỗi lọc cuối cho ffmpeg rawvideo RGB24: ép chính xác kích thước `width×height`
/// (tỉ lệ `cover` không kéo méo) trước khi lật gương và áp bộ lọc màu để mọi frame đều đúng
/// `width * height * 3` byte trên mọi webcam 4:3 hoặc 16:9.
pub fn build_rgb24_webcam_vf(
    base_vf: Option<&str>,
    filter: WebcamFilter,
    mirror: bool,
    width: u32,
    height: u32,
) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(4);
    if let Some(base) = base_vf.filter(|b| !b.trim().is_empty()) {
        parts.push(base.to_string());
    }
    parts.push(format!(
        "scale={width}:{height}:force_original_aspect_ratio=increase,crop={width}:{height}"
    ));
    if mirror {
        parts.push("hflip".to_string());
    }
    if let Some(vf) = filter.ffmpeg_vf() {
        parts.push(vf.to_string());
    }
    parts.join(",")
}

pub struct VideoCapture {
    /// NAL H264 (có start code).
    pub nals: Receiver<Vec<u8>>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    child_aux: Arc<Mutex<Option<Child>>>,
}

impl VideoCapture {
    pub fn start(device: &str, width: u32, height: u32, fps: u32) -> Result<Self, VideoError> {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = sync_channel::<Vec<u8>>(60);
        let child = Arc::new(Mutex::new(None));
        let stop2 = stop.clone();
        let child2 = child.clone();
        let device = device.to_string();
        thread::spawn(move || {
            let gop = (fps * 2).max(15).to_string();
            let fps_s = fps.max(10).to_string();
            let (in_args, vf_opt) = camera_input_and_filter_args(
                std::env::consts::OS,
                &device,
                width,
                height,
                false,
            );
            // Đặt `-r <fps>` ở phía encoder (không ép `-framerate` phía v4l2 để tránh webcam 30fps
            // từ chối 15fps). Bỏ `slice-max-size=1100` (từng chẻ 1 frame thành 8-12 slice gây rách hình
            // khi gửi sang điện thoại) và bật `aud=1:repeat-headers=1` để gom trọn vẹn từng Access Unit;
            // `packetize_zrtc_annexb` sẽ tự phân mảnh chuẩn ZRTC 1140B.
            let mut cmd = Command::new(ffmpeg_executable());
            apply_no_window(&mut cmd);
            cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
            cmd.args(&in_args);
            if let Some(vf) = vf_opt.as_deref() {
                cmd.args(["-vf", vf]);
            }
            cmd.args([
                "-c:v", "libx264",
                "-preset", "ultrafast",
                "-tune", "zerolatency",
                "-profile:v", "baseline",
                "-level", "3.1",
                "-pix_fmt", "yuv420p",
                "-r", &fps_s,
                "-g", &gop,
                "-keyint_min", &fps_s,
                "-x264-params", "aud=1:repeat-headers=1:annexb=1:bframes=0:scenecut=0",
                "-b:v", "700k",
                "-maxrate", "950k",
                "-bufsize", "1200k",
                "-f", "h264", "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
            let c = cmd.spawn();
            let mut c = match c {
                Ok(c) => c,
                Err(_) => return,
            };
            let mut stdout = match c.stdout.take() {
                Some(s) => s,
                None => return,
            };
            *child2.lock().unwrap() = Some(c);
            let mut parser = AnnexBParser::new();
            let mut buf = [0u8; 8192];
            loop {
                if stop2.load(Ordering::Relaxed) {
                    break;
                }
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        for nal in parser.push(&buf[..n]) {
                            if tx.send(nal).is_err() {
                                return;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            for nal in parser.flush() {
                let _ = tx.send(nal);
            }
        });
        Ok(Self { nals: rx, stop, child, child_aux: Arc::new(Mutex::new(None)) })
    }

    /// Capture H.264 độ trễ thấp riêng cho **cuộc gọi nhóm** (không chạm `VideoCapture::start`
    /// của gọi 1-1): dùng V4L2 raw chuẩn `yuv420p` (tránh `-input_format mjpeg` tạo `yuvj420p` /
    /// `color_range=pc` khiến decoder phần cứng trên điện thoại render đen), truyền khung theo nhịp
    /// thực của webcam (`-use_wallclock_as_timestamps 1` + `-fps_mode passthrough`) để không nhân đôi
    /// khung theo cụm khi camera chạy 10–15 fps, và ép keyframe đều theo **thời gian thực 1.5s**
    /// (`-force_key_frames expr:gte(t,n_forced*1.5)`) giúp điện thoại hồi phục nhanh sau mất gói.
    pub fn start_realtime(device: &str, width: u32, height: u32, fps: u32) -> Result<Self, VideoError> {
        Self::start_realtime_with_filter(device, width, height, fps, WebcamFilter::None, false)
    }

    pub fn start_realtime_with_filter(device: &str, width: u32, height: u32, fps: u32, filter: WebcamFilter, mirror: bool) -> Result<Self, VideoError> {
        Self::start_realtime_with_effects(device, width, height, fps, filter, mirror, None)
    }

    /// Capture H.264 độ trễ thấp kèm bộ lọc màu, lật gương và tuỳ chọn tách nền AI cục bộ
    /// ([`crate::bg_effect::WebcamBackgroundConfig`]). Khi tách nền tắt hoặc chưa tải mô hình,
    /// chạy đường ống `ffmpeg` 1 tiến trình gốc với chi phí CPU bằng 0.
    pub fn start_realtime_with_effects(
        device: &str,
        width: u32,
        height: u32,
        fps: u32,
        filter: WebcamFilter,
        mirror: bool,
        bg: Option<crate::bg_effect::WebcamBackgroundConfig>,
    ) -> Result<Self, VideoError> {
        if let Some(bg_cfg) = bg.filter(|c| c.mode.needs_segmentation()) {
            match crate::bg_effect::BackgroundProcessor::from_config(&bg_cfg, width, height) {
                Ok(bg_proc) => {
                    return Self::start_realtime_with_bg_processor(
                        device, width, height, fps, filter, mirror, bg_proc,
                    );
                }
                Err(e) => {
                    eprintln!(
                        "[zalo-media] không nạp được tách nền webcam ({e}), fallback camera thường"
                    );
                }
            }
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = sync_channel::<Vec<u8>>(16);
        let child = Arc::new(Mutex::new(None));
        let child_aux = Arc::new(Mutex::new(None));
        let stop2 = stop.clone();
        let child2 = child.clone();
        let device = device.to_string();
        thread::spawn(move || {
            let fps_clamped = fps.clamp(12, 24);
            // Kết hợp giới hạn GOP theo số khung (`1.5 * fps_clamped`, tối đa 30) với
            // `-force_key_frames expr:gte(t,n_forced*1.5)` để luôn có IDR mỗi 1.5s thật
            // dù webcam đang giao 10 fps hay 24 fps.
            let gop = ((fps_clamped * 3) / 2).clamp(18, 30).to_string();
            let keyint_min = (fps_clamped / 2).clamp(8, 15).to_string();
            let (in_args, vf_opt) = camera_input_and_filter_args(
                std::env::consts::OS,
                &device,
                width,
                height,
                true,
            );
            let ffmpeg_bin = ffmpeg_executable();
            let pixel_candidates: &[Option<&str>] = if cfg!(target_os = "macos") {
                &[Some("nv12"), Some("uyvy422"), None]
            } else {
                &[None]
            };
            let mut parser = AnnexBParser::new();
            for (attempt_idx, mac_pix) in pixel_candidates.iter().enumerate() {
                if stop2.load(Ordering::Relaxed) {
                    break;
                }
                let mut eff_in_args = in_args.clone();
                if cfg!(target_os = "macos") {
                    if let Some(pos) = eff_in_args.iter().position(|a| a == "-pixel_format") {
                        if let Some(fmt) = mac_pix {
                            if let Some(slot) = eff_in_args.get_mut(pos + 1) {
                                *slot = (*fmt).to_string();
                            }
                        } else if pos + 1 < eff_in_args.len() {
                            eff_in_args.drain(pos..=pos + 1);
                        }
                    }
                }
                let mut cmd = Command::new(&ffmpeg_bin);
                apply_no_window(&mut cmd);
                cmd.args([
                    "-nostdin",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-fflags",
                    "nobuffer",
                    "-flags",
                    "low_delay",
                    "-use_wallclock_as_timestamps",
                    "1",
                ]);
                cmd.args(&eff_in_args);
                let combined_vf = build_webcam_vf(vf_opt.as_deref(), filter, mirror);
                if let Some(vf) = combined_vf.as_deref() {
                    cmd.args(["-vf", vf]);
                }
                cmd.args([
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                    "-profile:v",
                    "baseline",
                    "-level",
                    "3.1",
                    "-pix_fmt",
                    "yuv420p",
                    "-fps_mode",
                    "passthrough",
                    "-g",
                    &gop,
                    "-keyint_min",
                    &keyint_min,
                    "-force_key_frames",
                    "expr:gte(t,n_forced*1.5)",
                    "-x264-params",
                    "aud=1:repeat-headers=1:annexb=1:bframes=0:scenecut=0:rc-lookahead=0:sync-lookahead=0:slices=1:threads=1:vbv-maxrate=750:vbv-bufsize=400",
                    "-b:v",
                    "600k",
                    "-maxrate",
                    "750k",
                    "-bufsize",
                    "400k",
                    "-flush_packets",
                    "1",
                    "-f",
                    "h264",
                    "-",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
                let mut c = match cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("[zalo-media] ffmpeg camera spawn failed: {e}");
                        return;
                    }
                };
                // Xả ống `stderr` trên luồng nền song song (chỉ giữ tối đa 4 KB cuối) để tránh
                // đầy bộ đệm pipe của OS gây deadlock treo luồng hình khi gọi video kéo dài.
                let stderr_tail = Arc::new(Mutex::new(String::new()));
                let stderr_handle = c.stderr.take().map(|mut se| {
                    let tail = stderr_tail.clone();
                    thread::Builder::new()
                        .name("zalo-ffmpeg-stderr".into())
                        .spawn(move || {
                            let mut chunk = [0u8; 1024];
                            while let Ok(n) = se.read(&mut chunk) {
                                if n == 0 {
                                    break;
                                }
                                let text = String::from_utf8_lossy(&chunk[..n]);
                                if let Ok(mut buf) = tail.lock() {
                                    buf.push_str(&text);
                                    if buf.len() > 4096 {
                                        let mut cut = buf.len() - 4096;
                                        while cut < buf.len() && !buf.is_char_boundary(cut) {
                                            cut += 1;
                                        }
                                        buf.drain(..cut);
                                    }
                                }
                            }
                        })
                        .ok()
                });
                let Some(mut stdout) = c.stdout.take() else {
                    let _ = c.kill();
                    let _ = c.wait();
                    return;
                };
                *child2.lock().unwrap() = Some(c);
                let mut buf = [0u8; 4096];
                let mut total_bytes = 0usize;
                loop {
                    if stop2.load(Ordering::Relaxed) {
                        break;
                    }
                    match stdout.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            total_bytes = total_bytes.saturating_add(n);
                            for nal in parser.push(&buf[..n]) {
                                if tx.send(nal).is_err() {
                                    return;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                if let Some(mut child_proc) = child2.lock().ok().and_then(|mut g| g.take()) {
                    let _ = child_proc.wait();
                }
                if let Some(Some(h)) = stderr_handle {
                    let _ = h.join();
                }
                if total_bytes > 0 || stop2.load(Ordering::Relaxed) {
                    break;
                }
                let err_msg = stderr_tail
                    .lock()
                    .map(|g| g.trim().to_string())
                    .unwrap_or_default();
                let low = err_msg.to_ascii_lowercase();
                let is_pix_err = cfg!(target_os = "macos")
                    && attempt_idx + 1 < pixel_candidates.len()
                    && (low.contains("pixel format")
                        || low.contains("nv12")
                        || low.contains("uyvy422")
                        || low.contains("supported pixel"));
                if is_pix_err {
                    eprintln!(
                        "[zalo-media] avfoundation rejected pixel_format {:?}, retrying fallback",
                        mac_pix
                    );
                    continue;
                }
                if !err_msg.is_empty() {
                    eprintln!("[zalo-media] ffmpeg camera exited without frames: {err_msg}");
                }
                break;
            }
            for nal in parser.flush() {
                let _ = tx.send(nal);
            }
        });
        Ok(Self { nals: rx, stop, child, child_aux })
    }

    /// Đường ống 2 bước khi bật tách nền AI trong cuộc gọi:
    /// `ffmpeg (camera → rawvideo rgb24)` → [`crate::bg_effect::BackgroundProcessor`] →
    /// `ffmpeg (rawvideo rgb24 → libx264 Annex-B)`. Cả hai tiến trình con được thu hồi nguyên tử
    /// trong `stop()` / `Drop`.
    fn start_realtime_with_bg_processor(
        device: &str,
        width: u32,
        height: u32,
        fps: u32,
        filter: WebcamFilter,
        mirror: bool,
        mut bg_proc: crate::bg_effect::BackgroundProcessor,
    ) -> Result<Self, VideoError> {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = sync_channel::<Vec<u8>>(16);
        let child = Arc::new(Mutex::new(None));
        let child_aux = Arc::new(Mutex::new(None));
        let stop2 = stop.clone();
        let child_in_cell = child.clone();
        let child_out_cell = child_aux.clone();
        let device = device.to_string();
        thread::spawn(move || {
            let fps_clamped = fps.clamp(12, 20);
            let fps_s = fps_clamped.to_string();
            let size_s = format!("{width}x{height}");
            let gop = ((fps_clamped * 3) / 2).clamp(18, 30).to_string();
            let keyint_min = (fps_clamped / 2).clamp(8, 15).to_string();
            let (in_args, vf_opt) = camera_input_and_filter_args(
                std::env::consts::OS,
                &device,
                width,
                height,
                false,
            );
            let rgb_vf = build_rgb24_webcam_vf(vf_opt.as_deref(), filter, mirror, width, height);
            let ffmpeg_bin = ffmpeg_executable();
            let pixel_candidates: &[Option<&str>] = if cfg!(target_os = "macos") {
                &[Some("nv12"), Some("uyvy422"), None]
            } else {
                &[None]
            };

            let frame_bytes = (width as usize) * (height as usize) * 3;
            let mut frame = vec![0u8; frame_bytes];
            for mac_pix in pixel_candidates {
                if stop2.load(Ordering::Relaxed) {
                    break;
                }
                let mut eff_in_args = in_args.clone();
                if cfg!(target_os = "macos") {
                    if let Some(pos) = eff_in_args.iter().position(|a| a == "-pixel_format") {
                        if let Some(fmt) = mac_pix {
                            if let Some(slot) = eff_in_args.get_mut(pos + 1) {
                                *slot = (*fmt).to_string();
                            }
                        } else if pos + 1 < eff_in_args.len() {
                            eff_in_args.drain(pos..=pos + 1);
                        }
                    }
                }

                let mut cap_cmd = Command::new(&ffmpeg_bin);
                apply_no_window(&mut cap_cmd);
                cap_cmd.args([
                    "-nostdin",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-fflags",
                    "nobuffer",
                    "-flags",
                    "low_delay",
                ]);
                cap_cmd.args(&eff_in_args);
                cap_cmd
                    .args([
                        "-vf",
                        &rgb_vf,
                        "-r",
                        &fps_s,
                        "-f",
                        "rawvideo",
                        "-pix_fmt",
                        "rgb24",
                        "-",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                let mut cap_child = match cap_cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("[zalo-media] ffmpeg bg capture spawn failed: {e}");
                        return;
                    }
                };
                let Some(mut cap_stdout) = cap_child.stdout.take() else {
                    let _ = cap_child.kill();
                    let _ = cap_child.wait();
                    return;
                };
                *child_in_cell.lock().unwrap_or_else(|e| e.into_inner()) = Some(cap_child);

                // Đọc khung đầu tiên trước khi khởi chạy encoder: nếu avfoundation trên macOS
                // từ chối pixel_format (0 khung), tự động chuyển sang ứng viên kế tiếp.
                if cap_stdout.read_exact(&mut frame).is_err() {
                    if let Some(mut c) = child_in_cell
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    continue;
                }
                if stop2.load(Ordering::Relaxed) {
                    break;
                }

                let mut enc_cmd = Command::new(&ffmpeg_bin);
                apply_no_window(&mut enc_cmd);
                enc_cmd
                    .args([
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-f",
                        "rawvideo",
                        "-pix_fmt",
                        "rgb24",
                        "-video_size",
                        &size_s,
                        "-framerate",
                        &fps_s,
                        "-i",
                        "-",
                        "-c:v",
                        "libx264",
                        "-preset",
                        "ultrafast",
                        "-tune",
                        "zerolatency",
                        "-profile:v",
                        "baseline",
                        "-level",
                        "3.1",
                        "-pix_fmt",
                        "yuv420p",
                        "-g",
                        &gop,
                        "-keyint_min",
                        &keyint_min,
                        "-force_key_frames",
                        "expr:gte(t,n_forced*1.5)",
                        "-x264-params",
                        "aud=1:repeat-headers=1:annexb=1:bframes=0:scenecut=0:rc-lookahead=0:sync-lookahead=0:slices=1:threads=1:vbv-maxrate=750:vbv-bufsize=400",
                        "-b:v",
                        "600k",
                        "-maxrate",
                        "750k",
                        "-bufsize",
                        "400k",
                        "-flush_packets",
                        "1",
                        "-f",
                        "h264",
                        "-",
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                let mut enc_child = match enc_cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("[zalo-media] ffmpeg bg encoder spawn failed: {e}");
                        if let Some(mut c) = child_in_cell
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take()
                        {
                            let _ = c.kill();
                            let _ = c.wait();
                        }
                        return;
                    }
                };
                let Some(mut enc_stdin) = enc_child.stdin.take() else {
                    let _ = enc_child.kill();
                    let _ = enc_child.wait();
                    return;
                };
                let Some(mut enc_stdout) = enc_child.stdout.take() else {
                    let _ = enc_child.kill();
                    let _ = enc_child.wait();
                    return;
                };
                *child_out_cell.lock().unwrap_or_else(|e| e.into_inner()) = Some(enc_child);

                let stop_reader = stop2.clone();
                let tx_reader = tx.clone();
                let reader_handle = thread::spawn(move || {
                    let mut parser = AnnexBParser::new();
                    let mut buf = [0u8; 8192];
                    loop {
                        if stop_reader.load(Ordering::Relaxed) {
                            break;
                        }
                        match enc_stdout.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                for nal in parser.push(&buf[..n]) {
                                    if tx_reader.send(nal).is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    for nal in parser.flush() {
                        let _ = tx_reader.send(nal);
                    }
                });

                // Gửi khung đầu tiên đã đọc thành công rồi tiếp tục vòng lặp chính.
                bg_proc.process_rgb24_in_place(&mut frame, width, height);
                if enc_stdin.write_all(&frame).is_ok() {
                    while !stop2.load(Ordering::Relaxed) {
                        if cap_stdout.read_exact(&mut frame).is_err() {
                            break;
                        }
                        if stop2.load(Ordering::Relaxed) {
                            break;
                        }
                        bg_proc.process_rgb24_in_place(&mut frame, width, height);
                        if enc_stdin.write_all(&frame).is_err() {
                            break;
                        }
                    }
                }
                drop(enc_stdin);
                if let Some(mut c) = child_in_cell
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                if let Some(mut c) = child_out_cell
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                let _ = reader_handle.join();
                break;
            }
        });
        Ok(Self { nals: rx, stop, child, child_aux })
    }

    /// Capture màn hình / cửa sổ Linux qua PipeWire fd + node_id do xdg-desktop-portal
    /// ScreenCast cấp, dùng `gst-launch-1.0 pipewiresrc` → H.264 Annex-B baseline độ trễ thấp.
    #[cfg(target_os = "linux")]
    pub fn start_screen_pipewire(
        fd: std::os::unix::io::OwnedFd,
        node_id: u32,
        max_w: u32,
        fps: u32,
    ) -> Result<Self, VideoError> {
        use std::os::unix::io::AsRawFd;
        use std::os::unix::process::CommandExt;

        let has_plugin = |name: &str| -> bool {
            Command::new("gst-inspect-1.0")
                .arg(name)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
        if !has_plugin("pipewiresrc") {
            return Err(VideoError::Msg(
                "thiếu plugin GStreamer pipewiresrc (gstreamer1-plugin-pipewire)".into(),
            ));
        }
        let fps = fps.clamp(8, 30);
        let target_w = max_w.clamp(640, 1280) & !15;
        let target_h = ((target_w * 9) / 16) & !15;
        let gop = ((fps * 3) / 2).clamp(15, 30);
        // Thông số tương thích 100% decoder phần cứng Zalo mobile/PC:
        // single-slice (`slices=1`), constrained-baseline, bitrate kẹp VBV 700–900 kbps,
        // keyframe đều mỗi ~1.5s và chèn SPS/PPS trước mọi IDR (`config-interval=-1`).
        let enc_args: Vec<String> = if has_plugin("x264enc") {
            vec![
                "x264enc".into(),
                "tune=zerolatency".into(),
                "speed-preset=ultrafast".into(),
                "bitrate=750".into(),
                "vbv-buf-capacity=400".into(),
                "sliced-threads=false".into(),
                "byte-stream=true".into(),
                format!("key-int-max={gop}"),
                "bframes=0".into(),
                "option-string=repeat-headers=1:aud=1:slices=1:scenecut=0".into(),
            ]
        } else if has_plugin("openh264enc") {
            vec![
                "openh264enc".into(),
                "rate-control=bitrate".into(),
                "bitrate=700000".into(),
                "max-bitrate=900000".into(),
                "complexity=low".into(),
                "multi-thread=1".into(),
                "slice-mode=n-slices".into(),
                "num-slices=1".into(),
                "enable-frame-skip=true".into(),
                format!("gop-size={gop}"),
            ]
        } else {
            return Err(VideoError::Msg(
                "thiếu bộ mã hoá H.264 cho GStreamer (x264enc hoặc openh264enc)".into(),
            ));
        };

        let raw_fd = fd.as_raw_fd();
        let mut cmd = Command::new("gst-launch-1.0");
        cmd.args([
            "-q",
            "pipewiresrc",
            &format!("fd={raw_fd}"),
            &format!("path={node_id}"),
            "do-timestamp=true",
            "keepalive-time=1000",
            "!",
            "videorate",
            "!",
            &format!("video/x-raw,framerate={fps}/1"),
            "!",
            "videoscale",
            "add-borders=true",
            "!",
            &format!("video/x-raw,width={target_w},height={target_h}"),
            "!",
            "videoconvert",
            "!",
            "video/x-raw,format=I420",
            "!",
        ]);
        cmd.args(&enc_args);
        cmd.args([
            "!",
            "h264parse",
            "config-interval=-1",
            "!",
            "video/x-h264,stream-format=byte-stream,alignment=au,profile=constrained-baseline",
            "!",
            "fdsink",
            "fd=1",
        ]);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        // Bỏ FD_CLOEXEC chỉ cho đúng `raw_fd` ngay trước exec để gst-launch-1.0 kế thừa PipeWire fd.
        unsafe {
            cmd.pre_exec(move || {
                let flags = libc::fcntl(raw_fd, libc::F_GETFD);
                if flags >= 0 {
                    libc::fcntl(raw_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                }
                Ok(())
            });
        }

        let mut c = cmd
            .spawn()
            .map_err(|e| VideoError::Msg(format!("không chạy được gst-launch-1.0: {e}")))?;
        drop(fd);

        let mut stdout = c
            .stdout
            .take()
            .ok_or_else(|| VideoError::Msg("gst-launch-1.0 thiếu stdout".into()))?;
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = sync_channel::<Vec<u8>>(16);
        let child = Arc::new(Mutex::new(Some(c)));
        let stop2 = stop.clone();
        thread::spawn(move || {
            let mut parser = AnnexBParser::new();
            let mut buf = [0u8; 8192];
            loop {
                if stop2.load(Ordering::Relaxed) {
                    break;
                }
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        for nal in parser.push(&buf[..n]) {
                            if tx.send(nal).is_err() {
                                return;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            for nal in parser.flush() {
                let _ = tx.send(nal);
            }
        });
        Ok(Self { nals: rx, stop, child, child_aux: Arc::new(Mutex::new(None)) })
    }

    /// Fallback capture màn hình X11 (`ffmpeg -f x11grab`) cho môi trường không có portal ScreenCast.
    #[cfg(target_os = "linux")]
    pub fn start_screen_x11(max_w: u32, fps: u32) -> Result<Self, VideoError> {
        let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0.0".into());
        let fps = fps.clamp(8, 30);
        let max_w = max_w.clamp(640, 1920);
        let gop = (fps * 3).max(30);
        let scale_filter = format!("scale='min({max_w},iw)':-2,format=yuv420p");
        let mut c = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "x11grab",
                "-framerate",
                &fps.to_string(),
                "-i",
                &display,
                "-vf",
                &scale_filter,
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-profile:v",
                "baseline",
                "-g",
                &gop.to_string(),
                "-b:v",
                "1500k",
                "-f",
                "h264",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| VideoError::Msg(format!("không chạy được ffmpeg x11grab: {e}")))?;

        let mut stdout = c
            .stdout
            .take()
            .ok_or_else(|| VideoError::Msg("ffmpeg x11grab thiếu stdout".into()))?;
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = sync_channel::<Vec<u8>>(16);
        let child = Arc::new(Mutex::new(Some(c)));
        let stop2 = stop.clone();
        thread::spawn(move || {
            let mut parser = AnnexBParser::new();
            let mut buf = [0u8; 8192];
            loop {
                if stop2.load(Ordering::Relaxed) {
                    break;
                }
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        for nal in parser.push(&buf[..n]) {
                            if tx.send(nal).is_err() {
                                return;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            for nal in parser.flush() {
                let _ = tx.send(nal);
            }
        });
        Ok(Self { nals: rx, stop, child, child_aux: Arc::new(Mutex::new(None)) })
    }

    /// Capture màn hình trên Windows (`ffmpeg -f gdigrab -i desktop`) → H.264 Annex-B baseline single-slice.
    #[cfg(target_os = "windows")]
    pub fn start_screen_windows(max_w: u32, fps: u32) -> Result<Self, VideoError> {
        let fps = fps.clamp(8, 30);
        let max_w = max_w.clamp(640, 1920) & !1;
        let gop = ((fps * 3) / 2).clamp(15, 30).to_string();
        let scale_filter = format!("scale='min({max_w},iw)':-2,format=yuv420p");
        let mut cmd = Command::new(ffmpeg_executable());
        apply_no_window(&mut cmd);
        let c = cmd
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "gdigrab",
                "-framerate",
                &fps.to_string(),
                "-draw_mouse",
                "1",
                "-i",
                "desktop",
                "-vf",
                &scale_filter,
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-profile:v",
                "baseline",
                "-g",
                &gop,
                "-x264-params",
                "aud=1:repeat-headers=1:annexb=1:bframes=0:scenecut=0:slices=1",
                "-b:v",
                "1100k",
                "-maxrate",
                "1400k",
                "-bufsize",
                "800k",
                "-f",
                "h264",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                VideoError::Msg(format!(
                    "không chạy được ffmpeg gdigrab (hãy cài ffmpeg vào PATH): {e}"
                ))
            })?;

        Self::from_spawned_h264_child(c, "ffmpeg gdigrab")
    }

    /// Capture màn hình trên macOS (`ffmpeg -f avfoundation`) → H.264 Annex-B baseline single-slice.
    #[cfg(target_os = "macos")]
    pub fn start_screen_macos(max_w: u32, fps: u32) -> Result<Self, VideoError> {
        let fps = fps.clamp(8, 30);
        let max_w = max_w.clamp(640, 1920) & !1;
        let gop = ((fps * 3) / 2).clamp(15, 30).to_string();
        let screen_input = detect_macos_avfoundation_screen_input();
        let scale_filter = format!("scale='min({max_w},iw)':-2,format=yuv420p");
        let c = Command::new(ffmpeg_executable())
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "avfoundation",
                "-framerate",
                &fps.to_string(),
                "-capture_cursor",
                "1",
                "-i",
                &screen_input,
                "-vf",
                &scale_filter,
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-profile:v",
                "baseline",
                "-g",
                &gop,
                "-x264-params",
                "aud=1:repeat-headers=1:annexb=1:bframes=0:scenecut=0:slices=1",
                "-b:v",
                "1100k",
                "-maxrate",
                "1400k",
                "-bufsize",
                "800k",
                "-f",
                "h264",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| VideoError::Msg(format!("không chạy được ffmpeg avfoundation: {e}")))?;

        Self::from_spawned_h264_child(c, "ffmpeg avfoundation")
    }

    #[allow(dead_code)]
    fn from_spawned_h264_child(mut c: Child, label: &str) -> Result<Self, VideoError> {
        let mut stdout = c
            .stdout
            .take()
            .ok_or_else(|| VideoError::Msg(format!("{label} thiếu stdout")))?;
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = sync_channel::<Vec<u8>>(16);
        let child = Arc::new(Mutex::new(Some(c)));
        let stop2 = stop.clone();
        thread::spawn(move || {
            let mut parser = AnnexBParser::new();
            let mut buf = [0u8; 8192];
            loop {
                if stop2.load(Ordering::Relaxed) {
                    break;
                }
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        for nal in parser.push(&buf[..n]) {
                            if tx.send(nal).is_err() {
                                return;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            for nal in parser.flush() {
                let _ = tx.send(nal);
            }
        });
        Ok(Self { nals: rx, stop, child, child_aux: Arc::new(Mutex::new(None)) })
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut c) = self
            .child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(mut c) = self
            .child_aux
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for VideoCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Định dạng khung xem trước webcam: JPEG (khi không tách nền) hoặc RGB24 trực tiếp
/// (khi tách nền AI bật để loại bỏ hoàn toàn bước nén/giải mã JPEG thừa).
pub enum WebcamPreviewFrame {
    Jpeg(Vec<u8>),
    Rgb24(Vec<u8>),
}

/// Xem trước webcam nhẹ cho Cài đặt: `ffmpeg` xuất thẳng MJPEG (hoặc RGB24 qua bộ tách nền AI
/// thuần Rust khi bật làm mờ/thay phông nền). `stop()`/Drop kill tiến trình ngay để tắt đèn LED webcam.
pub struct WebcamPreviewCapture {
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl WebcamPreviewCapture {
    pub fn start<F>(
        device: &str,
        width: u32,
        height: u32,
        fps: u32,
        filter: WebcamFilter,
        mirror: bool,
        on_frame: F,
    ) -> Result<Self, VideoError>
    where
        F: Fn(u32, u32, Vec<u8>) + Send + 'static,
    {
        Self::start_with_bg(device, width, height, fps, filter, mirror, None, move |w, h, frame| {
            if let WebcamPreviewFrame::Jpeg(jpg) = frame {
                on_frame(w, h, jpg);
            }
        })
    }

    pub fn start_with_bg<F>(
        device: &str,
        width: u32,
        height: u32,
        fps: u32,
        filter: WebcamFilter,
        mirror: bool,
        bg: Option<crate::bg_effect::WebcamBackgroundConfig>,
        on_frame: F,
    ) -> Result<Self, VideoError>
    where
        F: Fn(u32, u32, WebcamPreviewFrame) + Send + 'static,
    {
        let bg_processor = match bg.filter(|c| c.mode.needs_segmentation()) {
            Some(cfg) => Some(
                crate::bg_effect::BackgroundProcessor::from_config(&cfg, width, height)
                    .map_err(VideoError::Msg)?,
            ),
            None => None,
        };
        let (in_args, vf_opt) =
            camera_input_and_filter_args(std::env::consts::OS, device, width, height, false);
        let fps_s = fps.max(1).to_string();
        let mut cmd = Command::new(ffmpeg_executable());
        apply_no_window(&mut cmd);
        cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
        cmd.args(&in_args);

        let use_rgb24 = bg_processor.is_some();
        if use_rgb24 {
            let rgb_vf = build_rgb24_webcam_vf(vf_opt.as_deref(), filter, mirror, width, height);
            cmd.args([
                "-vf",
                &rgb_vf,
                "-r",
                &fps_s,
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "-",
            ]);
        } else {
            let combined_vf = build_webcam_vf(vf_opt.as_deref(), filter, mirror);
            if let Some(vf) = combined_vf.as_deref() {
                cmd.args(["-vf", vf]);
            }
            cmd.args(["-r", &fps_s, "-f", "mjpeg", "-q:v", "6", "-"]);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn()?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| VideoError::Msg("ffmpeg thiếu stdout".into()))?;
        let stop = Arc::new(AtomicBool::new(false));
        let child_cell = Arc::new(Mutex::new(Some(child)));
        let stop_thread = stop.clone();
        let worker = thread::spawn(move || {
            if let Some(mut proc) = bg_processor {
                let frame_bytes = (width as usize) * (height as usize) * 3;
                let mut frame = vec![0u8; frame_bytes];
                while !stop_thread.load(Ordering::Relaxed) {
                    if stdout.read_exact(&mut frame).is_err() {
                        break;
                    }
                    if stop_thread.load(Ordering::Relaxed) {
                        return;
                    }
                    proc.process_rgb24_in_place(&mut frame, width, height);
                    if stop_thread.load(Ordering::Relaxed) {
                        return;
                    }
                    on_frame(width, height, WebcamPreviewFrame::Rgb24(frame.clone()));
                }
                return;
            }
            let mut acc: Vec<u8> = Vec::new();
            let mut buf = [0u8; 16_384];
            loop {
                if stop_thread.load(Ordering::Relaxed) {
                    break;
                }
                // Giới hạn buffer 4 MB chống OOM khi ffmpeg/luồng ra lỗi.
                if acc.len() > 4 * 1024 * 1024 {
                    acc.clear();
                }
                let n = match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                acc.extend_from_slice(&buf[..n]);
                loop {
                    let Some(soi) = acc.windows(2).position(|w| w == [0xFF, 0xD8]) else {
                        if acc.len() > 1 {
                            acc.drain(..acc.len() - 1);
                        }
                        break;
                    };
                    if soi > 0 {
                        acc.drain(..soi);
                    }
                    let Some(eoi) = acc[2..]
                        .windows(2)
                        .position(|w| w == [0xFF, 0xD9])
                        .map(|p| p + 2)
                    else {
                        break;
                    };
                    let end = eoi + 2;
                    let frame: Vec<u8> = acc.drain(..end).collect();
                    if stop_thread.load(Ordering::Relaxed) {
                        return;
                    }
                    on_frame(width, height, WebcamPreviewFrame::Jpeg(frame));
                }
            }
        });
        Ok(Self { stop, child: child_cell, worker: Some(worker) })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut c) = self
            .child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for WebcamPreviewCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct VideoDecoder {
    /// Gửi H264 (Annex-B) vào decoder; `None` sau `finish()`.
    pub incoming: Option<SyncSender<Vec<u8>>>,
    /// JPEG frame ra UI.
    pub frames: Receiver<Vec<u8>>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl VideoDecoder {
    pub fn start() -> Result<Self, VideoError> {
        let stop = Arc::new(AtomicBool::new(false));
        let (in_tx, in_rx) = sync_channel::<Vec<u8>>(60);
        let (out_tx, out_rx) = sync_channel::<Vec<u8>>(10);
        let child = Arc::new(Mutex::new(None));

        // writer
        {
            let stop = stop.clone();
            let child = child.clone();
            thread::spawn(move || {
                let mut cmd = Command::new(ffmpeg_executable());
                apply_no_window(&mut cmd);
                let c = cmd
                    .args([
                        "-hide_banner", "-loglevel", "error",
                        "-f", "h264", "-i", "-",
                        "-f", "mjpeg", "-q:v", "5", "-",
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn();
                let mut c = match c {
                    Ok(c) => c,
                    Err(_) => return,
                };
                let mut stdin = match c.stdin.take() {
                    Some(s) => s,
                    None => return,
                };
                let mut stdout = match c.stdout.take() {
                    Some(s) => s,
                    None => return,
                };
                *child.lock().unwrap() = Some(c);
                // reader thread cho JPEG
                let stop_r = stop.clone();
                thread::spawn(move || {
                    let mut buf = [0u8; 16384];
                    let mut acc = Vec::<u8>::new();
                    loop {
                        if stop_r.load(Ordering::Relaxed) {
                            break;
                        }
                        let n = match stdout.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => n,
                            Err(_) => break,
                        };
                        acc.extend_from_slice(&buf[..n]);
                        // tách JPEG SOI..EOI
                        loop {
                            let soi = acc.windows(2).position(|w| w == [0xFF, 0xD8]);
                            let Some(soi) = soi else {
                                if acc.len() > 1 {
                                    acc.drain(..acc.len() - 1);
                                }
                                break;
                            };
                            if soi > 0 {
                                acc.drain(..soi);
                            }
                            let eoi = acc.windows(2).position(|w| w == [0xFF, 0xD9]);
                            let Some(eoi) = eoi else { break };
                            let end = eoi + 2;
                            let frame = acc[..end].to_vec();
                            acc.drain(..end);
                            if out_tx.send(frame).is_err() {
                                return;
                            }
                        }
                    }
                });
                while !stop.load(Ordering::Relaxed) {
                    match in_rx.recv() {
                        Ok(data) => {
                            if stdin.write_all(&data).is_err() {
                                break;
                            }
                            let _ = stdin.flush();
                        }
                        Err(_) => break,
                    }
                }
            });
        }
        Ok(Self { incoming: Some(in_tx), frames: out_rx, stop, child })
    }

    pub fn send(&self, data: Vec<u8>) -> Result<(), VideoError> {
        self.incoming
            .as_ref()
            .ok_or_else(|| VideoError::Msg("decoder đã finish".into()))?
            .send(data)
            .map_err(|e| VideoError::Msg(format!("decoder send: {e}")))
    }

    /// Đóng input (ffmpeg flush các frame còn lại).
    pub fn finish(&mut self) {
        self.incoming.take();
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Dò chỉ số `"Capture screen 0"` trong đầu ra `ffmpeg -f avfoundation -list_devices true`.
#[allow(dead_code)]
pub fn parse_avfoundation_screen_index(stderr_text: &str) -> Option<String> {
    let mut in_video = false;
    for line in stderr_text.lines() {
        if line.contains("AVFoundation video devices") {
            in_video = true;
            continue;
        }
        if line.contains("AVFoundation audio devices") {
            break;
        }
        if !in_video {
            continue;
        }
        if line.to_ascii_lowercase().contains("capture screen") {
            if let Some(after) = line.split("] [").nth(1) {
                if let Some((num, _)) = after.split_once(']') {
                    let trimmed = num.trim();
                    if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
                        return Some(format!("{trimmed}:none"));
                    }
                }
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn detect_macos_avfoundation_screen_input() -> String {
    if let Ok(out) = Command::new(ffmpeg_executable())
        .args(["-hide_banner", "-f", "avfoundation", "-list_devices", "true", "-i", ""])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
    {
        let text = String::from_utf8_lossy(&out.stderr);
        if let Some(found) = parse_avfoundation_screen_index(&text) {
            return found;
        }
    }
    "1:none".to_string()
}

/// Chia NAL thành payload RTP ≤ max (giữ start code ở fragment đầu).
pub fn packetize_nal(nal: &[u8], max: usize) -> Vec<Vec<u8>> {
    if nal.len() <= max || max < 8 {
        return vec![nal.to_vec()];
    }
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < nal.len() {
        let end = (pos + max).min(nal.len());
        out.push(nal[pos..end].to_vec());
        pos = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_split() {
        let mut p = AnnexBParser::new();
        let data = [0, 0, 0, 1, 0x67, 0x11, 0, 0, 1, 0x68, 0x22];
        let first = p.push(&data);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0], vec![0, 0, 0, 1, 0x67, 0x11]);
        let rest = p.flush();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0], vec![0, 0, 1, 0x68, 0x22]);
    }

    #[test]
    fn packetize() {
        let nal = vec![0u8; 3000];
        let parts = packetize_nal(&nal, 1200);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].len(), 1200);
        assert_eq!(parts[2].len(), 600);
    }

    #[test]
    fn decode_h264_to_jpeg() {
        if std::process::Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let dir = std::env::temp_dir().join("zalo-media-test");
        std::fs::create_dir_all(&dir).unwrap();
        let h264 = dir.join("t.h264");
        let st = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner", "-loglevel", "error", "-y",
                "-f", "lavfi", "-i", "testsrc=size=160x120:rate=5", "-t", "1",
                "-c:v", "libx264", "-preset", "ultrafast", "-f", "h264",
            ])
            .arg(&h264)
            .status()
            .unwrap();
        assert!(st.success());
        let data = std::fs::read(&h264).unwrap();
        let mut dec = VideoDecoder::start().unwrap();
        dec.send(data).unwrap();
        dec.finish();
        let frame = dec.frames.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(&frame[..2], &[0xFF, 0xD8]);
        assert_eq!(&frame[frame.len() - 2..], &[0xFF, 0xD9]);
        dec.stop();
    }

    #[test]
    fn camera_args_per_os_format_cleanly() {
        let (lin, lin_vf) = camera_input_and_filter_args("linux", "/dev/video0", 640, 480, true);
        assert_eq!(
            lin,
            vec!["-f", "v4l2", "-video_size", "640x480", "-i", "/dev/video0"]
        );
        assert_eq!(lin_vf.as_deref(), Some("setpts=PTS-STARTPTS"));

        let (win, win_vf) =
            camera_input_and_filter_args("windows", "HD Pro Webcam C920", 640, 480, true);
        assert_eq!(
            win,
            vec!["-f", "dshow", "-rtbufsize", "64M", "-i", "video=HD Pro Webcam C920"]
        );
        assert!(win_vf.unwrap().contains("scale=640:480"));

        let (mac, mac_vf) = camera_input_and_filter_args("macos", "0", 640, 480, false);
        assert_eq!(
            mac,
            vec![
                "-f",
                "avfoundation",
                "-pixel_format",
                "nv12",
                "-framerate",
                "30",
                "-i",
                "0:none"
            ]
        );
        assert!(mac_vf.unwrap().contains("format=yuv420p"));
    }

    #[test]
    fn avfoundation_screen_index_parser_finds_capture_screen() {
        let sample = "\
[AVFoundation indev @ 0x1] AVFoundation video devices:\n\
[AVFoundation indev @ 0x1] [0] FaceTime HD Camera\n\
[AVFoundation indev @ 0x1] [1] Capture screen 0\n\
[AVFoundation indev @ 0x1] AVFoundation audio devices:\n\
[AVFoundation indev @ 0x1] [0] MacBook Pro Microphone\n";
        assert_eq!(
            parse_avfoundation_screen_index(sample).as_deref(),
            Some("1:none")
        );
    }

    #[test]
    fn webcam_filter_keys_roundtrip_and_rejects_injection() {
        assert_eq!(WebcamFilter::ALL.len(), 6);
        assert_eq!(
            WebcamFilter::ALL.iter().map(|f| f.as_key()).collect::<Vec<_>>(),
            vec!["none", "bright", "warm", "cool", "soft_skin", "mono"]
        );
        for f in WebcamFilter::ALL {
            assert_eq!(WebcamFilter::from_key(f.as_key()), *f, "key={}", f.as_key());
        }
        assert_eq!(WebcamFilter::from_key("  BRIGHT "), WebcamFilter::Bright);
        assert_eq!(WebcamFilter::from_key("Soft_Skin"), WebcamFilter::SoftSkin);
        // Chuỗi lạ / tiêm -vf tự do → fallback None tuyệt đối.
        assert_eq!(WebcamFilter::from_key(""), WebcamFilter::None);
        assert_eq!(WebcamFilter::from_key("unknown"), WebcamFilter::None);
        assert_eq!(
            WebcamFilter::from_key("eq=brightness=1;hflip"),
            WebcamFilter::None
        );
        assert_eq!(
            WebcamFilter::from_key("bright,eq=contrast=2"),
            WebcamFilter::None
        );
        assert_eq!(WebcamFilter::None.ffmpeg_vf(), None);
        assert_eq!(
            WebcamFilter::Mono.ffmpeg_vf(),
            Some("hue=s=0")
        );
    }

    #[test]
    fn build_webcam_vf_combines_base_mirror_filter_in_order() {
        assert_eq!(build_webcam_vf(None, WebcamFilter::None, false), None);
        assert_eq!(build_webcam_vf(Some(""), WebcamFilter::None, false), None);
        assert_eq!(build_webcam_vf(Some("  "), WebcamFilter::None, false), None);
        assert_eq!(
            build_webcam_vf(Some("scale=640:480"), WebcamFilter::None, false).as_deref(),
            Some("scale=640:480")
        );
        assert_eq!(
            build_webcam_vf(None, WebcamFilter::None, true).as_deref(),
            Some("hflip")
        );
        assert_eq!(
            build_webcam_vf(None, WebcamFilter::Mono, false).as_deref(),
            Some("hue=s=0")
        );
        assert_eq!(
            build_webcam_vf(Some("scale=640:480"), WebcamFilter::Bright, true).as_deref(),
            Some("scale=640:480,hflip,eq=brightness=0.10:contrast=1.08:saturation=1.08")
        );
    }
}
