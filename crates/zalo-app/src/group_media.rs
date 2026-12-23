//! Media cuộc gọi nhóm (Zavi SFU): audio đa-SSRC + video.
//!
//! Xử lý truyền tải RTP/SRTP âm thanh và hình ảnh trực tiếp trong `zalo-app`.
//! Video nhận được chuyển nguyên H.264 (Annex-B) cho tầng controller giải mã.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use zalo_core::call::relay::RelayClient;
use zalo_core::call::rtp::{PT_H264, PT_H264_PARAM, PT_HEVC, PT_HEVC_PARAM, PT_OPUS};
use zalo_core::call::srtp::{SrtpKey, SESSION_KEY_LEN};
use zalo_core::call::transport::MediaTransport;
use zalo_media::audio::GroupAudioEngine;

use crate::call_video::H264Assembler;

#[derive(Debug, Clone)]
pub struct InboundVideoFrame {
    pub annexb: Vec<u8>,
    pub key: bool,
    pub hevc: bool,
    pub ssrc: u32,
}

pub enum GroupVideoFrame {
    Compressed(InboundVideoFrame),
}

#[derive(Debug, Clone)]
pub enum MediaEvent {
    PeerEnded,
    RequestKeyframe,
    PeerCamera(bool),
    GroupSpeaking { ssrc: u32, on: bool },
    MicLevel(f32),
    AudioDeviceFailed(&'static str),
    DeviceBusy {
        kind: String,
        device: String,
        holder_profile_id: String,
        holder_name: String,
    },
}

const GROUP_VIDEO_STATS: &[u8] = include_bytes!("group_video_stats.bin");

/// Bộ đếm nhận/gửi media nhóm cho log 5s (`gmedia_stats`).
static G_RX_TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static G_RX_VIDEO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static G_RX_AUDIO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static G_FRAMES_PUSHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static G_TX_AUDIO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static G_TX_VIDEO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static G_TX_KEY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static G_RX_PLI: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn g_ssrcs() -> &'static std::sync::Mutex<std::collections::HashMap<u32, u64>> {
    static M: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<u32, u64>>> =
        std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}
fn g_first_bytes() -> &'static std::sync::Mutex<std::collections::HashMap<u8, u64>> {
    static M: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<u8, u64>>> =
        std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}
fn g_stats_reset() {
    G_RX_TOTAL.store(0, Ordering::Relaxed);
    G_RX_VIDEO.store(0, Ordering::Relaxed);
    G_RX_AUDIO.store(0, Ordering::Relaxed);
    G_FRAMES_PUSHED.store(0, Ordering::Relaxed);
    G_TX_AUDIO.store(0, Ordering::Relaxed);
    G_TX_VIDEO.store(0, Ordering::Relaxed);
    G_TX_KEY.store(0, Ordering::Relaxed);
    G_RX_PLI.store(0, Ordering::Relaxed);
    g_ssrcs().lock().unwrap().clear();
    g_first_bytes().lock().unwrap().clear();
}

fn probe_record(_kind: &str, _label: &str, _v: &Value) {}

fn preferred_audio(data_dir: Option<&std::path::Path>) -> (String, String) {
    match data_dir {
        Some(dir) => crate::call_engine::preferred_audio_devices(dir),
        None => crate::call_engine::system_default_audio_devices(),
    }
}

#[derive(Debug, Clone)]
pub struct GroupMediaConfig {
    pub relays: Vec<SocketAddr>,
    /// Địa chỉ RTCP riêng của SFU (`rtcpaddr`), nếu có.
    pub rtcp_relays: Vec<SocketAddr>,
    pub session: String,
    pub srtp_key: String,
    pub call_id: u32,
    pub own_short: u32,
    pub host_short: u32,
    pub video: bool,
    /// uid ngắn của các thành viên khác trong phòng (để gửi `0x0d` danh sách người nhận).
    pub peers: Vec<u32>,
    /// Thư mục dữ liệu ứng dụng để đọc cấu hình thiết bị âm thanh đã lưu.
    pub data_dir: Option<std::path::PathBuf>,
}

/// Luồng ZRTC media đa-SSRC cho cuộc gọi nhóm: thu mic Opus + giải mã SRTP theo từng SSRC + trộn PCM 20 ms + báo active speaker + H.264 video.
pub struct GroupMediaRunner {
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    speaker_off: Arc<AtomicBool>,
    cam_on: Arc<AtomicBool>,
    dropped_video: Arc<AtomicBool>,
    relay: Arc<RelayClient>,
    transport: Arc<MediaTransport>,
    video_out: std::sync::mpsc::SyncSender<(Vec<u8>, bool, Option<u64>)>,
    event_tx: mpsc::UnboundedSender<MediaEvent>,
    audio: Arc<Mutex<Option<GroupAudioEngine>>>,
    mic_lease: Arc<Mutex<Option<crate::media_lock::MediaDeviceLease>>>,
    /// UID ngắn của các thành viên đang ở trong phòng (gồm cả bản thân), dùng cho
    /// `ReqForward 0x0d` mỗi giây. Session cập nhật khi roster đổi.
    members: Arc<Mutex<Vec<u32>>>,
    own_uid: u32,
    /// Vai trong phòng (callee/host) để quyết định có gửi `0x0d` hay không.
    is_callee: bool,
    threads: Vec<JoinHandle<()>>,
}

impl GroupMediaRunner {
    pub fn start(
        cfg: GroupMediaConfig,
        video_tx: mpsc::Sender<GroupVideoFrame>,
        event_tx: mpsc::UnboundedSender<MediaEvent>,
    ) -> Result<Self, String> {
        g_stats_reset();
        if cfg.relays.is_empty() {
            return Err("thiếu relay gọi nhóm".into());
        }
        if cfg.session.len() < SESSION_KEY_LEN && cfg.srtp_key.len() < SESSION_KEY_LEN {
            return Err("session/srtpKey nhóm quá ngắn".into());
        }
        if cfg.own_short == 0 {
            return Err("thiếu uid ngắn của bản thân trong phòng nhóm".into());
        }

        let mut relay = RelayClient::bind().map_err(|e| format!("UDP group relay: {e}"))?;
        let is_callee = cfg.host_short != 0 && cfg.host_short != cfg.own_short;
        // Chế độ `0x0d` đọc runtime từ `ZCALL_GROUP_SUBSCRIBE` hoặc
        // `/tmp/zalux-group-subscribe`: `off` | `host` | `full` (mặc định).
        // Đổi file giữa cuộc gọi để A/B mà không cần rebuild.
        let subscriber_cfg = subscriber_config(is_callee);
        relay.set_p2p_side(if is_callee { 1 } else { 0 });
        handshake_group_relay(&mut relay, &cfg)?;
        relay.set_own_ssrc(cfg.own_short);
        if is_callee {
            relay.set_register_ssrc(cfg.own_short);
        }
        let ssrc_relay = {
            let r = relay.register_ssrc();
            if r != 0 { r } else { cfg.own_short }
        };
        let media_addr = relay.server().unwrap_or(cfg.relays[0]);
        let relay = Arc::new(relay);
        if !cfg.session.is_empty() && relay.stream_id() != Some([0, 0, 0, 0]) {
            let _ = relay.send_group_zavi_ping(
                cfg.call_id,
                !is_callee,
                &cfg.session,
                true,
                true,
                cfg.video,
            );
            // Không gửi `cmd=0x02` stream register: chỉ init `0x0b/0x04` + ping
            // `0x33/0x01`. Gửi thêm 0x02 có thể khiến SFU hiểu nhầm trạng thái stream.
            // Công bố đúng layer mình thật sự encode/gửi (xem
            // `zalux_publish_layers`).
            let _ = relay.send_group_quality_config(zalux_publish_layers(is_callee));
            // Manual video control `0x20/0x0a` chỉ gửi khi bật/tắt camera,
            // không gửi lúc vào phòng.
            // Đồng hồ tham chiếu + multi-sync (`0x21/0x0f`, `0x21/0x0e`): đầu bên
            // kia dùng để tin NTP `ID13`, thiếu thì có thể bỏ frame.
            let rr = relay.send_group_reference_clock(cfg.own_short, cfg.call_id, 0);
            let mr = relay.send_group_multi_sync(cfg.own_short, cfg.call_id, 0);
            probe_record(
                "group_sync_clock",
                if rr.is_ok() && mr.is_ok() { "sent" } else { "send_err" },
                &json!({ "subs": ["0x0f", "0x0e"] }),
            );
            // Subscription `0x0d` ngay sau handshake — theo vai host/callee.
            if let Some((include_self, peer_mask)) = subscriber_cfg {
                let _ = relay.send_group_subscribers(
                    cfg.own_short,
                    &cfg.peers,
                    include_self,
                    peer_mask,
                );
            }
        }

        let (outbound_key, inbound_primary, inbound_fallback): (&str, &str, Option<&str>) =
            if cfg.srtp_key.len() >= SESSION_KEY_LEN {
                (
                    &cfg.srtp_key,
                    &cfg.srtp_key,
                    (cfg.session.len() >= SESSION_KEY_LEN).then_some(cfg.session.as_str()),
                )
            } else {
                (&cfg.session, &cfg.session, None)
            };

        let transport = Arc::new(
            MediaTransport::new(
                relay.clone(),
                media_addr,
                outbound_key,
                cfg.own_short,
                ssrc_relay,
            )
            .map_err(|e| format!("group media transport: {e}"))?,
        );
        // Zavi nhóm (đã xác thực từ log live `audio#0..4`: `raw=2a.. -> out=48..`):
        // cả audio (`audSrtpNoSeq = 1`) lẫn video (`srtpNoSeq = 1`) đều dùng SRTP mode
        // `noseq` (key = `srtpKey` 30 ký tự đầu của sessId, IV bỏ `seq`, không tag HMAC).
        // Chiều nhận audio vẫn giữ `GroupAudioCrypto` auto-detect để tương thích cả peer plaintext.
        transport.enable_plain_media();
        transport.enable_audio_noseq();
        transport.enable_video_noseq();
        // Client iPhone thật gửi extension video 5 word (ID 3/5/12/13), trong đó ID 12
        // mang spatial/temporal layer. Thiếu extension này SFU không phân loại được luồng
        // video của ta → không chuyển tiếp cho các thành viên.
        transport.enable_group_video_ext();
        // Giữ loại stream đã hoạt động với 1-1 (`0x03` audio / `0x0d` video):
        // thử `0x04`/`0x0e` không cải thiện video và có thể làm mất audio.
        // (SFU→client dùng 0x04/0x0e; chiều ngược lại vẫn là 0x03/0x0d.)
        if let Some(rtcp) = cfg.rtcp_relays.first() {
            transport.set_rtcp_addr(*rtcp);
        }
        transport
            .enable_multi_ssrc_remote(inbound_primary, inbound_fallback)
            .map_err(|e| format!("group SRTP inbound key: {e}"))?;

        let (mic_dev, speaker_dev) = preferred_audio(cfg.data_dir.as_deref());
        let mic_lease_val = match crate::media_lock::acquire_for_current_profile(
            crate::media_lock::MediaDeviceKind::Microphone,
            &mic_dev,
            false,
        ) {
            Ok(lease) => lease,
            Err(busy) => {
                let _ = event_tx.send(MediaEvent::DeviceBusy {
                    kind: "microphone".to_string(),
                    device: mic_dev.clone(),
                    holder_profile_id: busy.holder_profile_id().to_string(),
                    holder_name: busy.holder_name().to_string(),
                });
                None
            }
        };
        let mut audio = match GroupAudioEngine::start(cfg.own_short, &mic_dev, &speaker_dev) {
            Ok(a) => a,
            Err(_) if mic_dev != "default" || speaker_dev != "default" => {
                GroupAudioEngine::start(cfg.own_short, "default", "default")
                    .map_err(|e| format!("group audio engine: {e}"))?
            }
            Err(e) => return Err(format!("group audio engine: {e}")),
        };
        let captured = audio
            .take_captured()
            .ok_or_else(|| "không lấy được kênh thu mic nhóm".to_string())?;
        let speaking_rx = audio
            .take_speaking()
            .ok_or_else(|| "không lấy được kênh active speaker nhóm".to_string())?;
        let level_rx = audio.take_level();
        let device_health = audio.device_health();
        let incoming = audio.incoming.clone();
        let muted = audio.muted_flag();
        let speaker_off = Arc::new(AtomicBool::new(false));
        let cam_on = Arc::new(AtomicBool::new(cfg.video));
        let dropped_video = Arc::new(AtomicBool::new(false));
        let (video_out, video_in_rx) =
            std::sync::mpsc::sync_channel::<(Vec<u8>, bool, Option<u64>)>(8);
        let event_tx_runner = event_tx.clone();
        let audio = Arc::new(Mutex::new(Some(audio)));
        let mic_lease = Arc::new(Mutex::new(mic_lease_val));
        let members = Arc::new(Mutex::new(group_member_uids(&cfg.peers, cfg.own_short)));

        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();

        // Chu kỳ bảo trì ZRTC + RTCP (100 ms): không bật single-peer watchdog 12s vì phòng nhóm
        // có thể chưa ai bật mic hoặc thành viên vào muộn (liveness do `12097 group/ping` quyết định).
        {
            let relay = relay.clone();
            let transport = transport.clone();
            let stop = stop.clone();
            let muted_flag = muted.clone();
            let cam_flag = cam_on.clone();
            let session_blob = cfg.session.clone();
            let call_id_u32 = cfg.call_id;
            let is_host = !is_callee;
            let members = members.clone();
            let is_callee_loop = is_callee;
            let own_uid = cfg.own_short;
            let video = cfg.video;
            let t0 = Instant::now();
            threads.push(std::thread::spawn(move || {
                let mut ticks: u64 = 0;
                let mut fwd_seq: u32 = 1;
                let mut fwd_inited = false;
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    ticks += 1;
                    let has_relay = relay.stream_id() != Some([0, 0, 0, 0]);
                    if has_relay && !fwd_inited && ticks >= 2 {
                        let c_on = cam_flag.load(Ordering::Relaxed);
                        let _ = relay.send_req_forward_camera(c_on, if c_on { 0 } else { 9 });
                        fwd_inited = true;
                    }
                    // TWCC (`0x05`) chỉ cần ~0.7 gói/s; engine cũ gửi 10/s.
                    if ticks % 15 == 0 {
                        transport.send_twcc();
                    }
                    // Video RTCP (`0x0f`) native ~6 gói/s — dày hơn audio report.
                    if ticks % 2 == 0 {
                        transport.send_video_rtcp();
                    }
                    if ticks % 10 == 0 {
                        if has_relay {
                            let rx_sec = transport.take_rx_audio_second();
                            let _ = relay.send_req_forward_status(fwd_seq, rx_sec);
                            fwd_seq = fwd_seq.wrapping_add(1);
                        }
                        transport.send_rtcp_reports();
                    }
                    if has_relay && ticks % 20 == 0 {
                        let _ = relay.send_keepalive(t0.elapsed().as_millis() as u32);
                    }
                    // Client thật gửi `0x0c` (3 lớp spatial) và `0x0d` (subscription toàn roster,
                    // gồm cả bản thân, mask 0xff) **mỗi ~1 giây**. Thiếu `0x0d`, SFU không
                    // chuyển video của ta cho các thành viên khác (và giữ chiều nhận ở base layer).
                    if has_relay && ticks % 10 == 0 {
                        // Thứ tự khởi tạo chuẩn: gửi `0x0c` (cấu hình publish layers) TRƯỚC,
                        // rồi `0x0d` (subscription). Engine cũ gửi ngược.
                        // Layers giống hệt client thật theo vai (host 960-max).
                        let qr =
                            relay.send_group_quality_config(zalux_publish_layers(is_callee_loop));
                        static QUALITY_LOG_N: std::sync::atomic::AtomicU32 =
                            std::sync::atomic::AtomicU32::new(0);
                        if QUALITY_LOG_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 5 {
                            probe_record(
                                "group_quality_announce",
                                if qr.is_ok() { "sent" } else { "send_err" },
                                &json!({ "tick": ticks }),
                            );
                        }
                        if let Some((include_self, peer_mask)) =
                            subscriber_config(is_callee_loop)
                        {
                            let roster = members
                                .lock()
                                .map(|g| g.clone())
                                .unwrap_or_default();
                            let sr = relay.send_group_subscribers(
                                own_uid,
                                &roster,
                                include_self,
                                peer_mask,
                            );
                            static SUBSCRIBER_LOG_N: std::sync::atomic::AtomicU32 =
                                std::sync::atomic::AtomicU32::new(0);
                            if SUBSCRIBER_LOG_N
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                < 5
                            {
                                probe_record(
                                    "group_subscribers_announce",
                                    if sr.is_ok() { "sent" } else { "send_err" },
                                    &json!({ "count": roster.len() }),
                                );
                            }
                        }
                    }
                    // Stats video `PT 100` (~2 gói/s) khi camera bật — client thật luôn gửi;
                    // thiếu gói này SFU không forward video của publisher.
                    if has_relay && ticks % 5 == 0 && cam_flag.load(Ordering::Relaxed) {
                        let _ = transport.send_video_stats(
                            t0.elapsed().as_micros() as u64,
                            GROUP_VIDEO_STATS,
                        );
                    }
                    // `0x21/0x0f` chỉ gửi **một lần** lúc vào phòng, không lặp
                    // định kỳ.
                    if has_relay && !session_blob.is_empty() && ticks % 60 == 0 {
                        let unmuted = !muted_flag.load(Ordering::Relaxed);
                        let cam_now = cam_flag.load(Ordering::Relaxed);
                        let _ = relay.send_group_zavi_ping(
                            call_id_u32,
                            is_host,
                            &session_blob,
                            true,
                            unmuted,
                            cam_now,
                        );
                        // Không gửi stream register (xem lý do ở đầu GroupMediaRunner::start).
                    }
                    let _ = video;
                }
            }));
        }

        // Camera / Screen (WebCodecs H.264 Annex-B từ UI) → ZRTC `1c 80/00/40` → SRTP → relay nhóm.
        {
            let transport = transport.clone();
            let stop = stop.clone();
            let dropped = dropped_video.clone();
            let event_tx = event_tx.clone();
            threads.push(std::thread::spawn(move || {
                let mut errors = 0u32;
                let mut key_sent = false;
                while !stop.load(Ordering::Relaxed) {
                    match video_in_rx.recv_timeout(Duration::from_millis(250)) {
                        Ok((annexb, key, ts_us)) => {
                            let need_key = !key_sent || dropped.load(Ordering::Relaxed);
                            if !key && need_key {
                                let _ = event_tx.send(MediaEvent::RequestKeyframe);
                                continue;
                            }
                            match transport.send_video_annexb_at_us(&annexb, key, ts_us) {
                                Ok(()) => {
                                    G_TX_VIDEO.fetch_add(1, Ordering::Relaxed);
                                    if key {
                                        G_TX_KEY.fetch_add(1, Ordering::Relaxed);
                                    }
                                    probe_record(
                                        "group_video_tx",
                                        if key { "key" } else { "delta" },
                                        &json!({ "len": annexb.len() }),
                                    );
                                    if key {
                                        key_sent = true;
                                        dropped.store(false, Ordering::Relaxed);
                                    }
                                }
                                Err(e) => {
                                    if errors < 5 {
                                        eprintln!("gửi video nhóm thất bại: {e}");
                                    }
                                    errors = errors.saturating_add(1);
                                }
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            }));
        }

        // Giải mã nằm ở tầng controller (ffmpeg/JPEG); runner chỉ chuyển frame nén.
        let (dec_tx, dec_rx) = std::sync::mpsc::sync_channel::<InboundVideoFrame>(48);
        {
            let stop_fwd = stop.clone();
            let video_tx_fwd = video_tx;
            threads.push(std::thread::spawn(move || {
                while !stop_fwd.load(Ordering::Relaxed) {
                    match dec_rx.recv_timeout(Duration::from_millis(250)) {
                        Ok(frame) => {
                            let _ = video_tx_fwd.try_send(GroupVideoFrame::Compressed(frame));
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            }));
        }

        // Mic → Opus → SRTP → relay nhóm (giữ nhịp Opus im lặng 20 ms khi tắt mic hoặc môi trường không có PulseAudio).
        {
            let transport = transport.clone();
            let stop = stop.clone();
            let muted = muted.clone();
            threads.push(std::thread::spawn(move || {
                let mut errors = 0u32;
                let mut was_muted = false;
                let mut silence_enc = zalo_media::audio::OpusEncoder::new().ok();
                let silence_pcm = [0i16; zalo_media::audio::FRAME_SAMPLES];
                while !stop.load(Ordering::Relaxed) {
                    match captured.recv_timeout(Duration::from_millis(45)) {
                        Ok(mut pkt) => {
                            let is_muted = muted.load(Ordering::Relaxed);
                            if is_muted && !was_muted {
                                while captured.try_recv().is_ok() {}
                                if let Some(enc) = silence_enc.as_mut() {
                                    if let Ok(sil) = enc.encode(&silence_pcm) {
                                        pkt = sil;
                                    }
                                }
                            }
                            was_muted = is_muted;
                            if let Err(e) = transport.send_audio(&pkt) {
                                if errors < 5 {
                                    eprintln!("gửi audio nhóm thất bại: {e}");
                                }
                                errors = errors.saturating_add(1);
                            } else {
                                G_TX_AUDIO.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if let Some(enc) = silence_enc.as_mut() {
                                if let Ok(sil) = enc.encode(&silence_pcm) {
                                    if transport.send_audio(&sil).is_ok() {
                                        G_TX_AUDIO.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            }));
        }

        // Relay nhóm → SRTP đa-SSRC → bộ trộn Opus 20 ms + H.264/HEVC.
        {
            let relay_in = relay.clone();
            let transport = transport.clone();
            let stop = stop.clone();
            let event_tx_rx = event_tx.clone();
            let cfg_dir_dump = cfg.data_dir.clone();
            let audio_key_primary = SrtpKey::from_session_blob(inbound_primary).ok();
            let audio_key_fallback =
                inbound_fallback.and_then(|k| SrtpKey::from_session_blob(k).ok());
            threads.push(std::thread::spawn(move || {
                let mut errors = 0u32;
                let mut audio_crypto = GroupAudioCrypto::new(audio_key_primary, audio_key_fallback);
                let mut audio_log_n: u32 = 0;
                // Mỗi thành viên phát video trên SSRC riêng (thường = uid ngắn). Giữ bộ ghép
                // mảnh riêng theo SSRC; dùng chung một bộ sẽ trộn timestamp/seq của nhiều
                // người và làm hỏng hình khi có ≥2 camera cùng bật.
                let mut h264_map: std::collections::HashMap<u32, H264Assembler> =
                    std::collections::HashMap::new();
                let mut last_pli: std::collections::HashMap<u32, Instant> =
                    std::collections::HashMap::new();
                let mut wait_key: std::collections::HashMap<u32, bool> =
                    std::collections::HashMap::new();
                while !stop.load(Ordering::Relaxed) {
                    if relay_in.take_peer_ended() {
                        let _ = event_tx_rx.send(MediaEvent::PeerEnded);
                        break;
                    }
                    let recv = transport.try_recv_packet_with_roc();
                    if relay_in.take_keyframe_request() {
                        G_RX_PLI.fetch_add(1, Ordering::Relaxed);
                        let _ = event_tx_rx.send(MediaEvent::RequestKeyframe);
                    }
                    match recv {
                        Ok(Some((pkt, roc))) => {
                            G_RX_TOTAL.fetch_add(1, Ordering::Relaxed);
                            match pkt.payload_type {
                            PT_OPUS | 61 | 109 => {
                                G_RX_AUDIO.fetch_add(1, Ordering::Relaxed);
                                let ext = ((roc as u64) << 16) | pkt.seq as u64;
                                *g_ssrcs().lock().unwrap().entry(pkt.ssrc).or_insert(0) += 1;
                                let raw_head: String = pkt
                                    .payload
                                    .iter()
                                    .take(6)
                                    .map(|b| format!("{b:02x}"))
                                    .collect();
                                let (opus_payload, mode_label) = audio_crypto.resolve(
                                    pkt.ssrc,
                                    pkt.payload_type,
                                    roc,
                                    pkt.payload,
                                );
                                if audio_log_n < 5 {
                                    let out_head: String = opus_payload
                                        .iter()
                                        .take(6)
                                        .map(|b| format!("{b:02x}"))
                                        .collect();
                                    let line = format!(
                                        "audio#{} pt={} ssrc={} seq={} len={} mode={} raw={} out={}",
                                        audio_log_n,
                                        pkt.payload_type,
                                        pkt.ssrc,
                                        pkt.seq,
                                        opus_payload.len(),
                                        mode_label,
                                        raw_head,
                                        out_head
                                    );
                                    eprintln!("[gmedia] {line}");
                                    if let Some(dir) = &cfg_dir_dump {
                                        use std::io::Write;
                                        if let Ok(mut f) = std::fs::OpenOptions::new()
                                            .create(true)
                                            .append(true)
                                            .open(dir.join("group.log"))
                                        {
                                            let _ = writeln!(f, "[gmedia] {line}");
                                        }
                                    }
                                    audio_log_n += 1;
                                }
                                let _ = incoming.try_send((pkt.ssrc, ext, opus_payload));
                            }
                            PT_H264 | PT_H264_PARAM | PT_HEVC | PT_HEVC_PARAM => {
                                G_RX_VIDEO.fetch_add(1, Ordering::Relaxed);
                                *g_ssrcs().lock().unwrap().entry(pkt.ssrc).or_insert(0) += 1;
                                {
                                    static PKT_N: std::sync::atomic::AtomicU32 =
                                        std::sync::atomic::AtomicU32::new(0);
                                    let n = PKT_N.fetch_add(1, Ordering::Relaxed);
                                    if n < 5 {
                                        let head: String = pkt
                                            .payload
                                            .iter()
                                            .take(8)
                                            .map(|b| format!("{b:02x}"))
                                            .collect();
                                        eprintln!(
                                            "[gmedia] video#{} pt={} len={} seq={} ts={} m={} head={head}",
                                            n, pkt.payload_type, pkt.payload.len(), pkt.seq, pkt.timestamp, pkt.marker
                                        );
                                    }
                                }
                                let ssrc = pkt.ssrc;
                                if !h264_map.contains_key(&ssrc) && h264_map.len() >= 8 {
                                    continue;
                                }
                                let asm = h264_map.entry(ssrc).or_default();
                                let (frames, gap, frame_lost) = asm.push_with_loss(pkt, roc);
                                // Khi thực sự mất khung/mảnh (không phải nhảy 1 seq vô hại do PT 100),
                                // bật `wait_key` NGAY TRƯỚC khi duyệt `frames` để không bao giờ đẩy
                                // P-frame hỏng vào `libavcodec` (dứt lỗi `error while decoding MB`).
                                if frame_lost {
                                    wait_key.insert(ssrc, true);
                                }
                                // Giới hạn PLI tối đa 1 lần / 1.5s mỗi SSRC.
                                if gap || frame_lost {
                                    let should_pli = last_pli
                                        .get(&ssrc)
                                        .map(|t| t.elapsed() >= Duration::from_millis(1500))
                                        .unwrap_or(true);
                                    if should_pli {
                                        transport.send_pli();
                                        last_pli.insert(ssrc, Instant::now());
                                    }
                                }
                                for f in frames {
                                    if f.key {
                                        wait_key.insert(ssrc, false);
                                    } else if *wait_key.get(&ssrc).unwrap_or(&false) {
                                        continue;
                                    }
                                    probe_record(
                                        "group_video_rx",
                                        if f.key { "key" } else { "delta" },
                                        &json!({ "ssrc": ssrc, "len": f.annexb.len(), "hevc": f.hevc }),
                                    );
                                    let frame = InboundVideoFrame {
                                        annexb: f.annexb,
                                        key: f.key,
                                        hevc: f.hevc,
                                        ssrc,
                                    };
                                    if dec_tx.try_send(frame).is_err() {
                                        wait_key.insert(ssrc, true);
                                        let should_pli = last_pli
                                            .get(&ssrc)
                                            .map(|t| t.elapsed() >= Duration::from_millis(1500))
                                            .unwrap_or(true);
                                        if should_pli {
                                            transport.send_pli();
                                            last_pli.insert(ssrc, Instant::now());
                                        }
                                    } else {
                                        G_FRAMES_PUSHED.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                            _ => {}
                            }
                        },
                        Ok(None) => {}
                        Err(e) => {
                            if errors < 5 {
                                eprintln!("nhận audio nhóm thất bại: {e}");
                            }
                            errors = errors.saturating_add(1);
                        }
                    }
                }
            }));
        }

        // Log thống kê media nhóm mỗi 5s (rx/tx, video, frame đẩy decode, ssrc).
        {
            let stop = stop.clone();
            let relay_stats = relay.clone();
            let started = std::time::Instant::now();
            let log_dir = cfg.data_dir.clone();
            threads.push(std::thread::spawn(move || {
                let mut last = (0u64, 0u64, 0u64, 0u64);
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5000));
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let cur = (
                        G_RX_TOTAL.load(Ordering::Relaxed),
                        G_RX_VIDEO.load(Ordering::Relaxed),
                        G_RX_AUDIO.load(Ordering::Relaxed),
                        G_FRAMES_PUSHED.load(Ordering::Relaxed),
                    );
                    let secs = started.elapsed().as_secs();
                    if cur == last {
                        continue;
                    }
                    let ssrcs: Vec<(u32, u64)> = g_ssrcs()
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|(k, v)| (*k, *v))
                        .collect();
                    let line = format!(
                        "[{secs}] gmedia rx={} video={} audio={} frames={} tx_a={} tx_v={} tx_k={} rx_pli={} relay_rx={} ssrcs={:?}",
                        cur.0,
                        cur.1,
                        cur.2,
                        cur.3,
                        G_TX_AUDIO.load(Ordering::Relaxed),
                        G_TX_VIDEO.load(Ordering::Relaxed),
                        G_TX_KEY.load(Ordering::Relaxed),
                        G_RX_PLI.load(Ordering::Relaxed),
                        relay_stats.peer_rx_packets(),
                        ssrcs,
                    );
                    last = cur;
                    eprintln!("[gmedia] {line}");
                    if let Some(dir) = &log_dir {
                        use std::io::Write;
                        if let Ok(mut f) = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(dir.join("group.log"))
                        {
                            let _ = writeln!(f, "[gmedia] {line}");
                        }
                    }
                }
            }));
        }

        // Chuyển tiếp thay đổi người đang nói `(ssrc, on)` từ bộ trộn PCM sang vòng sự kiện `Session`.
        {
            let stop = stop.clone();
            let event_tx = event_tx.clone();
            threads.push(std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match speaking_rx.recv_timeout(Duration::from_millis(120)) {
                        Ok((ssrc, on)) => {
                            let _ = event_tx.send(MediaEvent::GroupSpeaking { ssrc, on });
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            }));
        }

        // Chuyển tiếp mức mic cho đồng hồ đo trên UI (giữ nhịp ~12 Hz từ engine).
        if let Some(level_rx) = level_rx {
            let stop = stop.clone();
            let event_tx = event_tx.clone();
            threads.push(std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    for device in device_health.take_failures() {
                        let _ = event_tx.send(MediaEvent::AudioDeviceFailed(device));
                    }
                    match level_rx.recv_timeout(Duration::from_millis(200)) {
                        Ok(lvl) => {
                            let _ = event_tx.send(MediaEvent::MicLevel(lvl));
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            }));
        }

        Ok(Self {
            stop,
            muted,
            speaker_off,
            cam_on,
            dropped_video,
            relay,
            transport,
            video_out,
            event_tx: event_tx_runner,
            audio,
            mic_lease,
            members,
            own_uid: cfg.own_short,
            is_callee,
            threads,
        })
    }

    /// Cập nhật roster (uid ngắn, gồm bản thân) và gửi `0x0d` ngay — client thật làm vậy
    /// mỗi khi có người được mời/vào/rời phòng, không chờ nhịp 1 giây.
    pub fn set_group_members(&self, uids: &[u32]) {
        // Thay thế toàn bộ roster (không cộng dồn) để người đã rời phòng cũng được
        // bỏ khỏi subscription `0x0d`.
        let mut list = uids.to_vec();
        if self.own_uid != 0 {
            list.push(self.own_uid);
        }
        list.sort_unstable();
        list.dedup();
        if let Ok(mut guard) = self.members.lock() {
            *guard = list.clone();
        }
        if let Some((include_self, peer_mask)) = subscriber_config(self.is_callee) {
            let _ = self.relay.send_group_subscribers(
                self.own_uid,
                &list,
                include_self,
                peer_mask,
            );
        }
    }

    pub fn set_muted(&self, on: bool) {
        self.muted.store(on, Ordering::Relaxed);
        if let Ok(guard) = self.audio.lock() {
            if let Some(audio) = guard.as_ref() {
                audio.set_muted(on);
            }
        }
    }

    pub fn set_speaker_off(&self, on: bool) {
        self.speaker_off.store(on, Ordering::Relaxed);
        if let Ok(guard) = self.audio.lock() {
            if let Some(audio) = guard.as_ref() {
                audio.set_speaker_off(on);
            }
        }
    }

    pub fn cam_flag(&self) -> Arc<AtomicBool> {
        self.cam_on.clone()
    }

    pub fn camera_on(&self) -> bool {
        self.cam_on.load(Ordering::Relaxed)
    }

    pub fn set_camera_on(&self, on: bool) {
        self.cam_on.store(on, Ordering::Relaxed);
        let _ = self
            .relay
            .send_req_forward_camera(on, if on { 0 } else { 9 });
        // KHÔNG gửi `ReqForward 0x0d` dạng 10 byte (count + layer + bitrate + w/h) nữa.
        // Bản tin `0x0d` chỉ mang danh sách đăng ký nhận luồng `[uid, mask]`;
        // cùng subCmd nhưng payload khác sẽ bị SFU/điện thoại hiểu sai. Cấu hình chất
        // lượng publish nằm ở `0x0c`, được gửi mỗi giây trong `GroupMediaRunner`.
    }

    pub fn relay_video_control(&self, extra: &str) {
        let _ = self.relay.send_group_video_control(extra);
    }

    pub fn request_peer_keyframe(&self) {
        self.transport.send_pli();
    }

    pub fn send_video_base64(&self, b64: &str, key_hint: bool, timestamp_us: Option<u64>) {
        if b64.is_empty() {
            return;
        }
        let Ok(bytes) = B64.decode(b64.trim()) else {
            return;
        };
        if bytes.is_empty() {
            return;
        }
        let mut annexb = Vec::with_capacity(bytes.len() + 4);
        let mut is_key = key_hint;
        for nal in split_annexb_nals(&bytes) {
            let raw = if nal.starts_with(&[0, 0, 0, 1]) {
                &nal[4..]
            } else if nal.starts_with(&[0, 0, 1]) {
                &nal[3..]
            } else {
                nal.as_slice()
            };
            if let Some(&hdr) = raw.first() {
                if matches!(hdr & 0x1f, 5 | 7) {
                    is_key = true;
                }
            }
            annexb.extend_from_slice(&nal);
        }
        if !annexb.is_empty() {
            probe_record(
                "group_video_in",
                if is_key { "key" } else { "delta" },
                &json!({ "len": annexb.len() }),
            );
            if let Err(std::sync::mpsc::TrySendError::Full(_)) =
                self.video_out.try_send((annexb, is_key, timestamp_us))
            {
                self.dropped_video.store(true, Ordering::Relaxed);
                let _ = self.event_tx.send(MediaEvent::RequestKeyframe);
            }
        }
    }

    /// Thử nghiệm điều khiển chất lượng video: gửi `ReqForward` với payload
    /// `[count=1][level][bitrate u32][width u16][height u16]`.
    pub fn probe_quality(&self, cmd: u8, sub: u8, level: u8, bitrate: u32, width: u16, height: u16) {
        let mut payload = Vec::with_capacity(10);
        payload.push(1);
        payload.push(level);
        payload.extend_from_slice(&bitrate.to_le_bytes());
        payload.extend_from_slice(&width.to_le_bytes());
        payload.extend_from_slice(&height.to_le_bytes());
        let _ = self.relay.send_req_forward_raw_cmd(cmd, sub, &payload);
        probe_record(
            "quality_probe",
            "sent",
            &json!({"cmd": cmd, "sub": sub, "level": level, "bitrate": bitrate, "w": width, "h": height}),
        );
    }

    pub fn set_audio_device(&self, kind: &str, id: &str) {
        if kind == "mic" {
            if let Ok(mut lease_g) = self.mic_lease.lock() {
                *lease_g = None;
                if let Ok(next) = crate::media_lock::acquire_for_current_profile(
                    crate::media_lock::MediaDeviceKind::Microphone,
                    id,
                    false,
                ) {
                    *lease_g = next;
                }
            }
        }
        if let Ok(guard) = self.audio.lock() {
            if let Some(audio) = guard.as_ref() {
                match kind {
                    "mic" => audio.set_input_device(id),
                    "speaker" => audio.set_output_device(id),
                    _ => {}
                }
            }
        }
    }

    pub fn stats(&self) -> (u32, u32) {
        self.transport.stats()
    }

    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }

    pub fn video_sender(&self) -> std::sync::mpsc::SyncSender<(Vec<u8>, bool, Option<u64>)> {
        self.video_out.clone()
    }

    pub fn relay_addr(&self) -> Option<SocketAddr> {
        self.relay.server()
    }

    pub fn stop(&mut self) {
        if self.stop.swap(true, Ordering::Relaxed) {
            return;
        }
        // Chỉ gửi RTCP BYE của riêng SSRC này; KHÔNG bắn `send_end_call(call_id)` để không huỷ phòng của người khác.
        self.transport.send_bye();
        let audio_opt = self.audio.lock().ok().and_then(|mut g| g.take());
        let lease_opt = self.mic_lease.lock().ok().and_then(|mut g| g.take());
        let handles: Vec<JoinHandle<()>> = std::mem::take(&mut self.threads);
        if audio_opt.is_some() || lease_opt.is_some() || !handles.is_empty() {
            std::thread::spawn(move || {
                if let Some(audio) = audio_opt {
                    audio.stop();
                }
                for handle in handles {
                    let _ = handle.join();
                }
                drop(lease_opt);
            });
        }
    }
}

impl Drop for GroupMediaRunner {
    fn drop(&mut self) {
        self.stop();
    }
}


fn subscriber_config(is_callee: bool) -> Option<(bool, u8)> {
    let raw = std::env::var("ZCALL_GROUP_SUBSCRIBE").ok().or_else(|| {
        std::fs::read_to_string("/tmp/zalux-group-subscribe")
            .ok()
            .map(|s| s.trim().to_string())
    });
    match raw.as_deref().map(str::trim) {
        Some("off" | "0" | "false") => None,
        Some("host" | "peers") => Some((false, 0x06)),
        Some("full") => Some((true, 0xff)),
        _ => {
            if is_callee {
                Some((true, 0x03))
            } else {
                Some((false, 0x06))
            }
        }
    }
}

/// Cấu hình layer phát video `0x0c` (`VidQualConfig`, đơn vị bitrate tính bằng **kbps**).
/// Chỉ công bố 1 layer khớp kích thước encoder thực gửi (640×480 @ 700 kbps) để SFU
/// không yêu cầu layer cao hơn khiến peer đứng hình.
fn zalux_publish_layers(_is_callee: bool) -> &'static [(u8, u32, u16, u16)] {
    &[(0, 700, 640, 480)]
}

fn group_member_uids(peers: &[u32], own: u32) -> Vec<u32> {
    let mut out: Vec<u32> = peers.iter().copied().filter(|&u| u != 0).collect();
    if own != 0 {
        out.push(own);
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn handshake_group_relay(relay: &mut RelayClient, cfg: &GroupMediaConfig) -> Result<(), String> {
    let host = if cfg.host_short != 0 {
        cfg.host_short
    } else {
        cfg.own_short
    };
    let is_callee = host != cfg.own_short;
    let is_host = !is_callee;
    let sess = if !cfg.session.is_empty() {
        cfg.session.as_str()
    } else {
        cfg.srtp_key.as_str()
    };
    let magic: [u8; 2] = if is_host { [0x01, 0x7e] } else { [0x01, 0x01] };
    let zavi_primary = zalo_core::call::zrtc::build_group_init_packet_magic_video(
        cfg.own_short,
        cfg.call_id,
        sess,
        true,
        true,
        magic,
        cfg.video,
    );
    let zavi_alt = zalo_core::call::zrtc::build_group_init_packet_magic_video(
        cfg.own_short,
        cfg.call_id,
        sess,
        true,
        true,
        [0x01, 0x01],
        cfg.video,
    );
    let fallback_1v1 = zalo_core::call::zrtc::build_init_packet_with(
        cfg.own_short,
        cfg.call_id,
        host,
        sess,
        if cfg.video || is_callee { 2 } else { 1 },
        if is_callee { 0x0c } else { 0x0b },
    );
    let primary_pkts = vec![zavi_primary.clone()];
    if relay
        .handshake_raw_packets(
            &cfg.relays[..1],
            &primary_pkts,
            cfg.call_id,
            Duration::from_millis(1800),
        )
        .is_ok()
    {
        return Ok(());
    }
    let all_pkts = vec![zavi_primary, zavi_alt, fallback_1v1];
    let mut res = relay.handshake_raw_packets(
        &cfg.relays[..1],
        &all_pkts,
        cfg.call_id,
        Duration::from_millis(2200),
    );
    if res.is_err() && cfg.relays.len() > 1 {
        res = relay.handshake_raw_packets(&cfg.relays, &all_pkts, cfg.call_id, Duration::from_secs(3));
    }
    res.map(|_| ()).map_err(|e| format!("group relay handshake: {e}"))
}

/// Kiểm tra nhanh byte TOC Opus theo RFC 6716 cho thoại mono Zalo VoIP (16 kHz / 20 ms).
fn is_plausible_voip_opus(payload: &[u8]) -> bool {
    let Some(&b0) = payload.first() else {
        return false;
    };
    let code = b0 & 0x03;
    let stereo = (b0 & 0x04) != 0;
    let config = b0 >> 3;
    // Thoại Zalo: mono, 1 khung/gói (code=0), 20 ms SILK/Hybrid/CELT (config 1,5,9,13,15,18,22,26,30).
    !stereo && code == 0 && matches!(config, 1 | 5 | 9 | 13 | 15 | 18 | 22 | 26 | 30)
}

/// Byte TOC chuẩn của Zalo VoIP 16 kHz WB SILK 20 ms mono (`0x48`, config=9).
fn is_zalo_wb_opus(payload: &[u8]) -> bool {
    payload.first().copied() == Some(0x48)
}

fn decrypt_audio_noseq(
    key: &SrtpKey,
    pt: u8,
    ssrc: u32,
    roc: u32,
    payload: &[u8],
) -> Option<Vec<u8>> {
    let mut raw = Vec::with_capacity(12 + payload.len());
    raw.extend_from_slice(&[0x80, pt & 0x7f, 0, 0, 0, 0, 0, 0]);
    raw.extend_from_slice(&ssrc.to_be_bytes());
    raw.extend_from_slice(payload);
    let dec = key.unprotect_noseq(&raw, roc).ok()?;
    (dec.len() >= 12).then(|| dec[12..].to_vec())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioPeerMode {
    Detecting {
        plain_hits: u8,
        primary_hits: u8,
        fallback_hits: u8,
        seen: u8,
    },
    Plain,
    NoSeqPrimary,
    NoSeqFallback,
}

/// Tự động nhận diện theo từng SSRC xem audio nhóm đi plaintext hay mã hoá `audSrtpNoSeq = 1`
/// (không đụng `crates/zalo-core/src/call/*` của luồng gọi 1-1).
struct GroupAudioCrypto {
    primary: Option<SrtpKey>,
    fallback: Option<SrtpKey>,
    modes: std::collections::HashMap<u32, AudioPeerMode>,
}

impl GroupAudioCrypto {
    fn new(primary: Option<SrtpKey>, fallback: Option<SrtpKey>) -> Self {
        Self {
            primary,
            fallback,
            modes: std::collections::HashMap::new(),
        }
    }

    fn resolve(
        &mut self,
        ssrc: u32,
        pt: u8,
        roc: u32,
        payload: Vec<u8>,
    ) -> (Vec<u8>, &'static str) {
        let mode = self.modes.entry(ssrc).or_insert(AudioPeerMode::Detecting {
            plain_hits: 0,
            primary_hits: 0,
            fallback_hits: 0,
            seen: 0,
        });
        match *mode {
            AudioPeerMode::Plain => (payload, "plain"),
            AudioPeerMode::NoSeqPrimary => {
                if let Some(ref k) = self.primary {
                    if let Some(dec) = decrypt_audio_noseq(k, pt, ssrc, roc, &payload) {
                        return (dec, "noseq_primary");
                    }
                }
                (payload, "plain_fb")
            }
            AudioPeerMode::NoSeqFallback => {
                if let Some(ref k) = self.fallback {
                    if let Some(dec) = decrypt_audio_noseq(k, pt, ssrc, roc, &payload) {
                        return (dec, "noseq_fallback");
                    }
                }
                (payload, "plain_fb")
            }
            AudioPeerMode::Detecting {
                mut plain_hits,
                mut primary_hits,
                mut fallback_hits,
                mut seen,
            } => {
                let plain_ok = is_plausible_voip_opus(&payload);
                let dec_primary = self
                    .primary
                    .as_ref()
                    .and_then(|k| decrypt_audio_noseq(k, pt, ssrc, roc, &payload));
                let primary_ok = dec_primary
                    .as_deref()
                    .map(is_plausible_voip_opus)
                    .unwrap_or(false);
                let primary_wb = dec_primary
                    .as_deref()
                    .map(is_zalo_wb_opus)
                    .unwrap_or(false);
                let dec_fallback = self
                    .fallback
                    .as_ref()
                    .and_then(|k| decrypt_audio_noseq(k, pt, ssrc, roc, &payload));
                let fallback_ok = dec_fallback
                    .as_deref()
                    .map(is_plausible_voip_opus)
                    .unwrap_or(false);
                let fallback_wb = dec_fallback
                    .as_deref()
                    .map(is_zalo_wb_opus)
                    .unwrap_or(false);

                // Trong cuộc gọi nhóm có `srtp_key`, audio dùng `audSrtpNoSeq = 1` (IV không đổi
                // theo `seq`). Nếu byte keystream đầu `ks[0]` vô tình làm ciphertext trùng một TOC
                // Opus hợp lệ (vd `0x48 ^ 0x20 = 0x68`), cả `plain_ok` và `primary_ok` đều `true`.
                // Vì vậy khi giải mã ra TOC Opus hợp lệ, LUÔN ưu tiên `NoSeqPrimary`/`NoSeqFallback`
                // trước `Plain`; chỉ chọn `Plain` khi không khóa nào giải mã ra TOC hợp lệ.
                seen = seen.saturating_add(1);
                if primary_ok && (!fallback_ok || primary_wb || !fallback_wb) {
                    primary_hits = primary_hits.saturating_add(1);
                } else if fallback_ok {
                    fallback_hits = fallback_hits.saturating_add(1);
                } else if plain_ok {
                    plain_hits = plain_hits.saturating_add(1);
                }

                let (out, label) = if primary_hits >= fallback_hits
                    && primary_hits >= plain_hits
                    && primary_hits > 0
                {
                    (dec_primary.unwrap_or(payload), "detect_noseq_primary")
                } else if fallback_hits >= plain_hits && fallback_hits > 0 {
                    (dec_fallback.unwrap_or(payload), "detect_noseq_fallback")
                } else {
                    (payload, "detect_plain")
                };

                if primary_hits >= 2 {
                    *mode = AudioPeerMode::NoSeqPrimary;
                    eprintln!("[gmedia] audio mode locked ssrc={ssrc} mode=noseq_primary");
                } else if fallback_hits >= 2 {
                    *mode = AudioPeerMode::NoSeqFallback;
                    eprintln!("[gmedia] audio mode locked ssrc={ssrc} mode=noseq_fallback");
                } else if plain_hits >= 2 {
                    *mode = AudioPeerMode::Plain;
                    eprintln!("[gmedia] audio mode locked ssrc={ssrc} mode=plain");
                } else if seen >= 6 {
                    *mode = if primary_hits >= fallback_hits
                        && primary_hits >= plain_hits
                        && self.primary.is_some()
                    {
                        AudioPeerMode::NoSeqPrimary
                    } else if fallback_hits >= plain_hits && self.fallback.is_some() {
                        AudioPeerMode::NoSeqFallback
                    } else {
                        AudioPeerMode::Plain
                    };
                } else {
                    *mode = AudioPeerMode::Detecting {
                        plain_hits,
                        primary_hits,
                        fallback_hits,
                        seen,
                    };
                }
                (out, label)
            }
        }
    }
}

fn split_annexb_nals(buf: &[u8]) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 2 < buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            let s = if i > 0 && buf[i - 1] == 0 { i - 1 } else { i };
            starts.push(s);
            i = if buf[s + 2] == 1 { s + 3 } else { s + 4 };
        } else {
            i += 1;
        }
    }
    if starts.is_empty() {
        return if buf.is_empty() {
            Vec::new()
        } else {
            let mut single = vec![0, 0, 0, 1];
            single.extend_from_slice(buf);
            vec![single]
        };
    }
    let mut out = Vec::with_capacity(starts.len());
    for (idx, &start) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).copied().unwrap_or(buf.len());
        if end > start {
            out.push(buf[start..end].to_vec());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscriber_config_matches_zcall_engine_roles() {
        // Khi không có env override: host dùng (false, 0x06), callee dùng (true, 0x03).
        if std::env::var("ZCALL_GROUP_SUBSCRIBE").is_err()
            && std::fs::metadata("/tmp/zalux-group-subscribe").is_err()
        {
            assert_eq!(subscriber_config(false), Some((false, 0x06)));
            assert_eq!(subscriber_config(true), Some((true, 0x03)));
        }
    }

    #[test]
    fn publish_layers_uses_single_kbps_layer() {
        let host = zalux_publish_layers(false);
        let callee = zalux_publish_layers(true);
        assert_eq!(host, &[(0, 700, 640, 480)]);
        assert_eq!(callee, &[(0, 700, 640, 480)]);
        assert!(host[0].1 < 10_000, "bitrate phải là kbps, không phải bps");
    }

    #[test]
    fn group_member_uids_sorts_dedups_and_drops_zero() {
        assert_eq!(group_member_uids(&[300, 0, 100, 300], 200), vec![100, 200, 300]);
    }

    #[test]
    fn group_audio_crypto_auto_detects_plain_and_noseq_opus() {
        let key = SrtpKey::from_session_blob("0123456789abcdefghijklmnopqrst").unwrap();
        let plain_opus = vec![0x48, 0x11, 0x22, 0x33, 0x44, 0x55];
        let mut rtp = vec![0x80, 112, 0, 1, 0, 0, 0, 0];
        rtp.extend_from_slice(&100589984u32.to_be_bytes());
        rtp.extend_from_slice(&plain_opus);
        let encrypted_rtp = key.protect_noseq(&rtp, 0).unwrap();
        let encrypted_payload = encrypted_rtp[12..].to_vec();

        // Trường hợp 1: SSRC gửi Opus mã hoá `audSrtpNoSeq` → phải tự giải mã ra đúng `plain_opus`.
        let mut crypto_enc = GroupAudioCrypto::new(Some(key.clone()), None);
        let (out1, _) = crypto_enc.resolve(100589984, 112, 0, encrypted_payload.clone());
        assert_eq!(out1, plain_opus);
        let (out2, _) = crypto_enc.resolve(100589984, 112, 0, encrypted_payload);
        assert_eq!(out2, plain_opus);
        assert_eq!(
            crypto_enc.modes.get(&100589984),
            Some(&AudioPeerMode::NoSeqPrimary)
        );

        // Trường hợp 2: SSRC gửi Opus plaintext → giữ nguyên plaintext.
        let mut crypto_plain = GroupAudioCrypto::new(Some(key.clone()), None);
        let (p1, _) = crypto_plain.resolve(2002, 112, 0, plain_opus.clone());
        let (p2, _) = crypto_plain.resolve(2002, 112, 0, plain_opus.clone());
        assert_eq!(p1, plain_opus);
        assert_eq!(p2, plain_opus);
        assert_eq!(crypto_plain.modes.get(&2002), Some(&AudioPeerMode::Plain));

        // Trường hợp 3 (hồi quy call=1051743106): ciphertext tình cờ có byte đầu trùng TOC Opus
        // hợp lệ (vd 0x68) giống plaintext → vẫn PHẢI ưu tiên giải mã `NoSeqPrimary` thay vì
        // khóa nhầm sang `Plain` gây tiếng rẹc rẹc.
        let colliding_ssrc = (1u32..20_000)
            .find(|&ssrc| {
                let mut probe = vec![0x80, 112, 0, 1, 0, 0, 0, 0];
                probe.extend_from_slice(&ssrc.to_be_bytes());
                probe.extend_from_slice(&plain_opus);
                key.protect_noseq(&probe, 0)
                    .ok()
                    .is_some_and(|enc| is_plausible_voip_opus(&enc[12..]))
            })
            .expect("phải tìm được SSRC tạo ciphertext đụng TOC Opus hợp lệ");
        let mut rtp_col = vec![0x80, 112, 0, 1, 0, 0, 0, 0];
        rtp_col.extend_from_slice(&colliding_ssrc.to_be_bytes());
        rtp_col.extend_from_slice(&plain_opus);
        let col_payload = key.protect_noseq(&rtp_col, 0).unwrap()[12..].to_vec();
        assert!(is_plausible_voip_opus(&col_payload));
        let mut crypto_col = GroupAudioCrypto::new(Some(key), None);
        let (c1, _) = crypto_col.resolve(colliding_ssrc, 112, 0, col_payload.clone());
        let (c2, _) = crypto_col.resolve(colliding_ssrc, 112, 0, col_payload);
        assert_eq!(c1, plain_opus);
        assert_eq!(c2, plain_opus);
        assert_eq!(
            crypto_col.modes.get(&colliding_ssrc),
            Some(&AudioPeerMode::NoSeqPrimary)
        );
    }
}
