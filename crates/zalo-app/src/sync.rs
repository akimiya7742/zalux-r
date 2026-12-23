//! Sync — đồng bộ lịch sử từ điện thoại (Zalo transfer sync).
//!
//! Trạng thái đồng bộ được quản lý bởi `SyncManager`, phát tiến trình qua
//! `AppCore::emit("sync-progress", ..)` và gửi khung điều khiển trên kênh `ws_out`.
//!
//! Quy trình đồng bộ: lấy danh sách hội thoại → yêu cầu chuẩn bị song song các lô tin
//! nhắn song song trong cửa sổ mở (`MAX_OPEN_MESSAGE_SIDS`) → giải mã theo từng
//! `syncId` → giải phóng 1 lần duy nhất khi toàn bộ hoàn tất.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::sync::mpsc;

use zalo_core::sync::{
    self as core_sync,
    proto::{self, Conversation},
    zproto::{Keypair, Zproto},
};

use crate::chat::media_label;
use crate::core::AppCore;

/// Số tin nhắn mỗi hội thoại trong 1 phiên đồng bộ — dùng `i32::MAX` (`2_147_483_647`)
/// để yêu cầu máy chủ trả trọn vẹn chiều sâu lịch sử tin nhắn và tệp đính kèm (`share.file`)
/// toàn bộ lịch sử & file (`share.file`) thay vì chỉ 100 tin gần nhất.
const PAGE_LIMIT: i64 = i32::MAX as i64;
/// Đồng bộ gần đây 1 lượt duy nhất mỗi hội thoại (`PAGE_LIMIT` = toàn bộ lịch sử).
const SINGLE_PASS_RECENT: bool = true;
/// Chạy đa vòng liên tục (nhiều chunk nhỏ <= 3.6 KB, KHÔNG release giữa các chunk) để
/// đồng bộ tới `MAX_SYNC_CONVS` hội thoại gần nhất mà không chạm giới hạn khung WS ~4 KB.
const SINGLE_MESSAGE_ROUND: bool = false;
/// Số hội thoại mỗi đợt yêu cầu (28 hội thoại, dưới ngưỡng 30 query/frame và < 4 KB khung WS).
const FIRST_CHUNK_CONVS: usize = 28;
/// Trần tối đa số phiên `syncId` mở song song trên máy chủ (`<= 5`).
const MAX_OPEN_MESSAGE_SIDS: usize = 4;
/// Giới hạn tổng số hội thoại gần nhất đồng bộ (10 đợt × 25 = 250 hội thoại gần nhất, tránh
/// tốn nhiều phút kéo các hội thoại chết nhiều năm trước ở tài khoản 700+ hội thoại).
const MAX_SYNC_CONVS: usize = 250;
/// Trần cứng kích thước JSON body của `CMD_SYNC_REQUEST` (máy chủ WS Zalo ngắt ngay nếu > ~4.096 B).
const MAX_SYNC_REQ_BYTES: usize = 3_600;
/// Độ ưu tiên cao (`priority = 1`) cho tất cả các đợt tin nhắn để điện thoại đẩy liên tục không bị throttle.
const FIRST_CHUNK_PRIORITY: i32 = 1;
/// Khoảng cách tối thiểu giữa 2 lần phát `sync-progress` trong lúc tải batch nhanh (tránh lag UI).
const EMIT_THROTTLE_MS: u64 = 250;
/// Không có gói/trạng thái nào trong bao lâu thì coi như điện thoại đã đóng.
const IDLE_TIMEOUT_SECS: u64 = 120;
const IDLE_TIMEOUT_MOBILE_IDLE_SECS: u64 = 180;
/// Điện thoại đang chuẩn bị dữ liệu (`status == 4`) có thể mất vài phút với kho tin lớn.
const IDLE_TIMEOUT_PREPARING_SECS: u64 = 300;
const IDLE_TIMEOUT_CONFIRM_SECS: u64 = 900;
/// Chu kỳ gửi lại `0x0250` đánh thức điện thoại khi im lặng.
const WAKEUP_INTERVAL_SECS: u64 = 45;
const MAX_WAKEUPS_PER_SYNC_ID: u32 = 4;

/// Trạng thái riêng cho từng phiên `syncId` trong pha đồng bộ tin nhắn đa luồng.
struct MsgSession {
    chunk_idx: u32,
    ek: Keypair,
    record: Option<Vec<u8>>,
    queries: Vec<core_sync::SyncQuery>,
    round_to: HashMap<String, i64>,
    counts: HashMap<String, u64>,
    round_last: Option<i64>,
    round_seen: HashSet<i64>,
    /// Số batch của `syncId` này đã nhận qua WS và đang nằm trong hàng đợi xử lý cục bộ.
    queued_batches: usize,
    /// Đã nhận batch mang cờ `is_last=true` qua WS (điện thoại đã đẩy đủ, chỉ chờ worker ghi DB).
    received_last: bool,
    done: bool,
    released: bool,
    reprepared: bool,
    status_code: i64,
    last_activity: Instant,
}

#[derive(Default)]
struct Inner {
    running: bool,
    phase: String,
    status: String,
    sync_id: String,
    ik: Option<Keypair>,
    ek: Option<Keypair>,
    record: Option<Vec<u8>>,
    convs: Vec<Conversation>,
    batches: u64,
    messages: u64,
    done: bool,
    error: Option<String>,
    ussidx: i64,
    page: u32,
    status_code: i64,
    last_activity: Option<Instant>,
    /// ts cũ nhất đã nhận của mỗi partition (để lùi trang).
    oldest: HashMap<String, i64>,
    /// số tin nhận trong phiên hiện tại của mỗi partition (phase cũ / fallback).
    counts: HashMap<String, u64>,
    /// partition đã lấy hết lịch sử.
    finished: HashSet<String>,
    /// `to` đã dùng cho CHỈ các hội thoại được hỏi ở đợt hiện tại.
    round_to: HashMap<String, i64>,
    /// globalId (partition) -> uid số + tên + cờ bạn bè.
    gmap: HashMap<String, Friend>,
    /// globalId của chính tài khoản.
    me_global: String,
    /// idx lớn nhất server báo `is_last` của vòng hiện tại (pha conversation).
    round_last: Option<i64>,
    /// các idx đã xử lý xong của vòng hiện tại (pha conversation).
    round_seen: HashSet<i64>,
    /// Trường `syncType` gửi trong `cmd 0x024e` (`0` = đồng bộ đầy đủ).
    sync_type: i32,
    /// `tempKey` từ QR confirm (nếu có) cho phiên đồng bộ ban đầu.
    temp_key: String,
    /// Chỉ số đợt (chunk) tiếp theo trong phase `"message"`.
    chunk_index: u32,
    /// Đã thử fallback 1 lần từ `sync_type = 1` sang `sync_type = 0` hay chưa.
    retried_manual_fallback: bool,
    /// Thế hệ phiên sync tăng đơn điệu để watchdog cũ tự thoát khi khởi động phiên mới.
    run_gen: u64,
    /// Mốc phát event `sync-progress` gần nhất để throttle UI khi batch về dồn dập.
    last_emit: Option<Instant>,
    /// Chỉ số chunk vừa hoàn thành (để UI refresh sidebar đúng 1 lần sau Chunk 0, không spam).
    last_chunk_done: Option<u32>,
    /// Các phiên `"message"` đang mở / đã xử lý, khóa theo `syncId` để giải mã chính xác từng phiên.
    sessions: HashMap<String, MsgSession>,
    /// Thứ tự tạo các `syncId` trong pha `"message"`.
    session_order: Vec<String>,
    /// Hàng đợi các đợt query hội thoại đã chia sẵn từ đầu pha `"message"`.
    pending_chunks: VecDeque<Vec<core_sync::SyncQuery>>,
    /// Tổng số đợt tin nhắn đã lên kế hoạch.
    total_chunks: u32,
    /// Số đợt tin nhắn đã nhận đủ toàn bộ batch.
    done_chunks: u32,
    /// Số lần đã re-prepare các gói bị rơi batch (tối đa 2 lần/phiên để không lặp vô hạn).
    reprepare_attempts: u32,
    /// Watermark đồng bộ tăng dần (`partition_key -> (min_ts, max_ts, full_synced)`) nạp từ SQLite.
    watermarks: HashMap<String, (i64, i64, bool)>,
    /// Chế độ đồng bộ toàn bộ (`start_full`): bỏ trần `MAX_SYNC_CONVS = 250` để kéo đủ mọi hội thoại.
    full_mode: bool,
    /// Các partition gặp lỗi giải mã protobuf/zstd trong phiên — tuyệt đối không đánh dấu `full_synced = true`.
    decode_failed_partitions: HashSet<String>,
    /// Số liệu tóm tắt cuối phiên để UI vẫn hiện "Đồng bộ xong" sau khi giải phóng buffer RAM.
    final_convs_count: usize,
    final_finished_count: usize,
}

impl Inner {
    /// Giải phóng toàn bộ buffer trung gian trong RAM sau khi đồng bộ kết thúc / lỗi / huỷ,
    /// giữ lại trạng thái tóm tắt (`status`, `done`, `error`, `messages`, `final_*_count`).
    fn clear_runtime_buffers(&mut self) {
        self.final_convs_count = self.final_convs_count.max(self.convs.len());
        self.final_finished_count = self.final_finished_count.max(self.finished.len());
        self.convs.clear();
        self.convs.shrink_to_fit();
        self.gmap.clear();
        self.gmap.shrink_to_fit();
        self.sessions.clear();
        self.sessions.shrink_to_fit();
        self.session_order.clear();
        self.session_order.shrink_to_fit();
        self.pending_chunks.clear();
        self.pending_chunks.shrink_to_fit();
        self.oldest.clear();
        self.oldest.shrink_to_fit();
        self.counts.clear();
        self.counts.shrink_to_fit();
        self.finished.clear();
        self.finished.shrink_to_fit();
        self.round_to.clear();
        self.round_to.shrink_to_fit();
        self.round_seen.clear();
        self.round_seen.shrink_to_fit();
        self.watermarks.clear();
        self.watermarks.shrink_to_fit();
        self.decode_failed_partitions.clear();
        self.decode_failed_partitions.shrink_to_fit();
        self.record = None;
        self.ek = None;
    }
}

#[derive(Clone)]
struct Friend {
    uid: String,
    name: String,
    is_friend: bool,
}

#[derive(Default)]
pub struct SyncManager {
    inner: Mutex<Inner>,
    queue: Mutex<Option<mpsc::UnboundedSender<core_sync::UploadBatch>>>,
    rpc_ack_waiters: Mutex<HashMap<String, tokio::sync::oneshot::Sender<(i64, String)>>>,
    /// Cờ huỷ đồng bộ không khoá (lock-free) để `worker`, `process_batch` và
    /// `save_sync_partition_batch_cancellable` dừng ngay trong < 5ms.
    cancel_flag: Arc<std::sync::atomic::AtomicBool>,
    /// Đánh thức ngay mọi tác vụ đang chờ tải HTTP hoặc `rx.recv()` khi người dùng bấm Huỷ.
    cancel_notify: Arc<tokio::sync::Notify>,
}

impl SyncManager {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Inner>, String> {
        self.inner.lock().map_err(|e| format!("sync lock: {e}"))
    }

    #[inline]
    fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(std::sync::atomic::Ordering::Acquire)
    }

    fn signal_cancel(&self) {
        self.cancel_flag
            .store(true, std::sync::atomic::Ordering::Release);
        self.cancel_notify.notify_waiters();
        if let Ok(mut w) = self.rpc_ack_waiters.lock() {
            w.clear();
        }
    }

    fn reset_cancel(&self) {
        self.cancel_flag
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

fn has_ws_out(core: &AppCore) -> bool {
    AppCore::lock(&core.ws_out)
        .map(|g| g.is_some())
        .unwrap_or(false)
}

/// Gửi lệnh sync qua WS, tự chờ WS tự nối lại tối đa 15s nếu kết nối bị ngắt chớp nhoáng giữa chừng.
async fn ws_send_with_reconnect(
    core: &AppCore,
    mgr: &Arc<SyncManager>,
    cmd: u16,
    sub: u8,
    body: &str,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut logged_wait = false;
    loop {
        match core.ws_send(cmd, sub, body) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let still_running = mgr.lock().map(|s| s.running).unwrap_or(false);
                if !still_running || Instant::now() >= deadline {
                    return Err(e);
                }
                if !logged_wait {
                    logged_wait = true;
                    slog(core, format!("WS reconnect wait before cmd=0x{cmd:04x}: {e}"));
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

/// Gửi `CMD_SYNC_REQUEST` và chờ phản hồi RPC ACK (`req_sync_msg_*`) tuần tự
/// để không dồn frame gây rớt socket; tự gửi lại 1 lần nếu WS rớt đúng lúc chờ ACK.
async fn ws_send_sync_rpc(
    core: &AppCore,
    mgr: &Arc<SyncManager>,
    req_id: &str,
    cmd: u16,
    sub: u8,
    body: &str,
) -> Result<(), String> {
    #[cfg(test)]
    let ack_timeout = Duration::from_millis(5);
    #[cfg(not(test))]
    let ack_timeout = Duration::from_millis(1800);

    for attempt in 0..2 {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if let Ok(mut w) = mgr.rpc_ack_waiters.lock() {
            w.insert(req_id.to_string(), tx);
        }
        if let Err(e) = ws_send_with_reconnect(core, mgr, cmd, sub, body).await {
            if let Ok(mut w) = mgr.rpc_ack_waiters.lock() {
                w.remove(req_id);
            }
            return Err(e);
        }
        match tokio::time::timeout(ack_timeout, rx).await {
            Ok(Ok((_err, _msg))) => return Ok(()),
            Ok(Err(_)) | Err(_) => {
                if let Ok(mut w) = mgr.rpc_ack_waiters.lock() {
                    w.remove(req_id);
                }
                // Nếu WS đang tạm rớt đúng lúc gửi gói, chờ nối lại và gửi lại 1 lần.
                if attempt == 0 && !has_ws_out(core) {
                    slog(core, format!("RPC {req_id} missed during WS reconnect -> retry"));
                    continue;
                }
                return Ok(());
            }
        }
    }
    Ok(())
}

impl AppCore {
    /// Gửi một lệnh qua WS realtime đang mở (dùng cho sync/call).
    pub(crate) fn ws_send(&self, cmd: u16, sub: u8, body: &str) -> Result<(), String> {
        let tx = {
            let slot = Self::lock(&self.ws_out)?;
            slot.clone()
        };
        let tx = tx.ok_or_else(|| "Chưa kết nối realtime, thử lại sau vài giây".to_string())?;
        tx.send((cmd, sub, body.to_string()))
            .map_err(|_| "Kết nối realtime đã đóng".to_string())
    }
}

// ---------------------------------------------------------------------------
// Trạng thái / log
// ---------------------------------------------------------------------------

fn collect_unreleased_sids(st: &mut Inner) -> Vec<String> {
    let mut sids = Vec::new();
    for sid in &st.session_order {
        if let Some(sess) = st.sessions.get_mut(sid) {
            if !sess.released && !sid.is_empty() {
                sess.released = true;
                sids.push(sid.clone());
            }
        }
    }
    if !st.sync_id.is_empty() && !sids.iter().any(|x| x == &st.sync_id) && st.phase == "conversation" {
        sids.push(st.sync_id.clone());
    }
    sids
}

fn progress_json(st: &Inner) -> Value {
    let (done_batches, total_batches, inflight_convs) = if st.phase == "message" && !st.sessions.is_empty() {
        let mut done_b = 0u64;
        let mut total_b = 0u64;
        let mut inflight = 0.0f64;
        for s in st.sessions.values() {
            if s.done {
                continue;
            }
            let sb_done = s.round_seen.len() as u64;
            let sb_tot = s
                .round_last
                .map(|l| (l + 1).max(1) as u64)
                .unwrap_or_else(|| (s.round_to.len() as u64).saturating_add(1));
            done_b += sb_done;
            total_b += sb_tot;
            if sb_tot > 0 {
                let frac = (sb_done.min(sb_tot) as f64 / sb_tot as f64).clamp(0.0, 1.0);
                inflight += (s.round_to.len() as f64) * frac;
            }
        }
        (done_b, total_b, inflight)
    } else {
        let chunk_size = st.round_to.len() as u64;
        let total_b = st
            .round_last
            .map(|l| (l + 1).max(1) as u64)
            .unwrap_or_else(|| {
                if st.phase == "message" && chunk_size > 0 {
                    chunk_size + 1
                } else if st.phase == "message" && !st.convs.is_empty() {
                    st.convs.len() as u64 + 1
                } else {
                    0
                }
            });
        let done_b = st.round_seen.len() as u64;
        let frac = if total_b > 0 {
            (done_b.min(total_b) as f64 / total_b as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (done_b, total_b, (chunk_size as f64) * frac)
    };
    let percent: u8 = if st.done && st.error.is_none() {
        100
    } else if !st.running {
        0
    } else if st.phase == "conversation" {
        match st.status_code {
            3 => 10,
            4 => 18,
            5 => 25,
            _ => 12,
        }
    } else if st.phase == "message" {
        let total_convs = st.convs.len().max(1) as f64;
        let finished_convs = st.finished.len().min(st.convs.len()) as f64;
        let effective_convs = (finished_convs + inflight_convs).min(total_convs);
        let ratio = (effective_convs / total_convs) * 70.0;
        (28.0 + ratio).round().clamp(28.0, 98.0) as u8
    } else {
        5
    };
    json!({
        "running": st.running,
        "phase": st.phase,
        "status": st.status,
        "status_code": st.status_code,
        "conversations": st.convs.len().max(st.final_convs_count),
        "finished_conversations": st.finished.len().max(st.final_finished_count),
        "batches": st.batches,
        "round_done": done_batches,
        "round_total": total_batches,
        "messages": st.messages,
        "percent": percent,
        "page": st.page,
        "chunk_done": st.last_chunk_done,
        "done": st.done,
        "error": st.error,
    })
}

fn emit(core: &AppCore, st: &Inner) {
    core.emit("sync-progress", progress_json(st));
}

fn emit_throttled(core: &AppCore, st: &mut Inner) {
    let due = st
        .last_emit
        .map(|t| t.elapsed() >= Duration::from_millis(EMIT_THROTTLE_MS))
        .unwrap_or(true);
    if due {
        st.last_emit = Some(Instant::now());
        core.emit("sync-progress", progress_json(st));
    }
}

const SYNC_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;

fn slog(core: &AppCore, msg: impl AsRef<str>) {
    use std::io::Write;
    let dir = core.account_data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let log_path = dir.join("sync.log");
    if std::fs::metadata(&log_path).is_ok_and(|m| m.len() >= SYNC_LOG_MAX_BYTES) {
        let _ = std::fs::rename(&log_path, dir.join("sync.log.1"));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    if let Ok(mut f) = opts.open(&log_path) {
        let _ = writeln!(f, "[{}] {}", now_ms() % 1_000_000, msg.as_ref());
    }
}

fn touch(st: &mut Inner) {
    st.last_activity = Some(Instant::now());
}

fn set_status(core: &AppCore, status: &str) {
    let mgr = core.sync.clone();
    if let Ok(mut st) = mgr.lock() {
        st.status = status.to_string();
        touch(&mut st);
        emit(core, &st);
    };
}

const ACTIVE_SYNC_IDS_KEY: &str = "active_sync_ids";

fn persist_active_sync_id(core: &AppCore, sid: &str) {
    let sid = sid.trim();
    if sid.is_empty() {
        return;
    }
    let mut list: Vec<String> = core
        .db
        .setting(ACTIVE_SYNC_IDS_KEY)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if !list.iter().any(|x| x == sid) {
        list.push(sid.to_string());
        if list.len() > 32 {
            let drop_n = list.len() - 32;
            list.drain(0..drop_n);
        }
        if let Ok(js) = serde_json::to_string(&list) {
            core.db.set_setting(ACTIVE_SYNC_IDS_KEY, &js);
        }
    }
}

fn clear_persisted_sync_ids(core: &AppCore) {
    core.db.set_setting(ACTIVE_SYNC_IDS_KEY, "[]");
}

/// Giải phóng mọi `syncId` mồ côi còn sót trong SQLite (vd. do app bị kill/crash giữa chừng)
/// ngay khi WS kết nối lại, giúp điện thoại thoát ngay trạng thái "Đang đồng bộ tin nhắn".
pub(crate) fn release_orphaned_sync_ids(core: &AppCore) {
    let running = core.sync.lock().map(|st| st.running).unwrap_or(false);
    if running {
        return;
    }
    let stale: Vec<String> = core
        .db
        .setting(ACTIVE_SYNC_IDS_KEY)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if stale.is_empty() {
        return;
    }
    let mut remaining: Vec<String> = Vec::new();
    for (i, sid) in stale.into_iter().enumerate() {
        let sid = sid.trim().to_string();
        if sid.is_empty() {
            continue;
        }
        let body = core_sync::release_body_with_reason(
            &sid,
            core_sync::RELEASE_USER_CANCEL,
            &format!("req_sync_orphan_{i}"),
        );
        if core
            .ws_send(core_sync::CMD_SYNC_RELEASE, 0, &body.to_string())
            .is_err()
        {
            remaining.push(sid);
        }
    }
    if remaining.is_empty() {
        clear_persisted_sync_ids(core);
    } else if let Ok(js) = serde_json::to_string(&remaining) {
        core.db.set_setting(ACTIVE_SYNC_IDS_KEY, &js);
    }
}

/// Khi nhận WS `transfer_status` / `upload_batch` cho một `syncId` lạ (do app vừa khởi động lại sau
/// khi bị kill giữa chừng), chủ động gửi `CMD_SYNC_RELEASE` (có dedup 15s) để điện thoại không bị kẹt.
fn release_unknown_orphan_sid(core: &AppCore, sid: &str) {
    let sid = sid.trim();
    if sid.is_empty() {
        return;
    }
    static RELEASED_ORPHANS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Instant>>> =
        std::sync::OnceLock::new();
    let map = RELEASED_ORPHANS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let now = Instant::now();
    if let Ok(mut g) = map.lock() {
        if g.get(sid)
            .is_some_and(|prev| now.saturating_duration_since(*prev) < Duration::from_secs(15))
        {
            return;
        }
        if g.len() > 64 {
            g.retain(|_, ts| now.saturating_duration_since(*ts) < Duration::from_secs(60));
        }
        g.insert(sid.to_string(), now);
    }
    let body = core_sync::release_body_with_reason(
        sid,
        core_sync::RELEASE_USER_CANCEL,
        "req_sync_orphan_ws",
    );
    let _ = core.ws_send(core_sync::CMD_SYNC_RELEASE, 0, &body.to_string());
}

fn release_sids_list(core: &AppCore, sids: Vec<String>, final_reason: u8, req_prefix: &str) {
    let len = sids.len();
    for (i, sid) in sids.into_iter().enumerate() {
        if sid.is_empty() {
            continue;
        }
        let reason = if i + 1 == len {
            final_reason
        } else {
            core_sync::RELEASE_OUTDATED
        };
        let req_id = if i + 1 == len {
            req_prefix.to_string()
        } else {
            format!("{req_prefix}_old_{i}")
        };
        let body = core_sync::release_body_with_reason(&sid, reason, &req_id);
        let _ = core.ws_send(core_sync::CMD_SYNC_RELEASE, 0, &body.to_string());
    }
    clear_persisted_sync_ids(core);
}

fn fail(core: &AppCore, msg: &str) {
    let mgr = core.sync.clone();
    let sids = {
        let Ok(mut st) = mgr.lock() else { return };
        st.error = Some(msg.to_string());
        st.status = format!("Lỗi: {msg}");
        st.running = false;
        st.done = true;
        let sids = collect_unreleased_sids(&mut st);
        st.phase.clear();
        st.clear_runtime_buffers();
        emit(core, &st);
        sids
    };
    slog(core, format!("FAIL {msg}"));
    release_sids_list(core, sids, core_sync::RELEASE_ERROR, "req_sync_err");
    if let Ok(mut q) = mgr.queue.lock() {
        *q = None;
    };
    let db_res = core.db.clone();
    std::thread::spawn(move || {
        db_res.resume_fts5_after_bulk_sync();
        db_res.shrink_memory();
    });
}

/// Hoàn tất an toàn phần đã đồng bộ khi đã nhận đủ dữ liệu gần nhất (>= 100 hội thoại)
/// nhưng điện thoại dừng/hết phiên ở các đợt tin cũ hơn.
fn complete_synced_so_far(core: &AppCore, reason: &str) {
    let guard = core.session_guard();
    let mgr = core.sync.clone();
    let (fin, msgs, sids) = {
        let Ok(mut st) = mgr.lock() else { return };
        if !st.running {
            return;
        }
        let fin = st.finished.len();
        let msgs = st.messages;
        st.running = false;
        st.done = true;
        st.error = None;
        let sids = collect_unreleased_sids(&mut st);
        st.phase.clear();
        st.status = format!("Đồng bộ hoàn tất: {msgs} tin nhắn ({fin} hội thoại)");
        st.last_emit = Some(Instant::now());
        st.clear_runtime_buffers();
        emit(core, &st);
        (fin, msgs, sids)
    };
    slog(
        core,
        format!("ALL DONE (partial={reason}) finished={fin} msgs={msgs}"),
    );
    release_sids_list(core, sids, core_sync::RELEASE_SUCCESS, "req_sync_msg_done");
    if let Ok(mut q) = mgr.queue.lock() {
        *q = None;
    }
    if !core.check_session_guard(&guard) {
        return;
    }
    let core_res = core.clone();
    tokio::spawn(async move {
        if !core_res.check_session_guard(&guard) {
            return;
        }
        let db_rep = core_res.db.clone();
        let core_chk = core_res.clone();
        let guard_chk = guard.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if core_chk.check_session_guard(&guard_chk) {
                db_rep.set_setting("initial_sync_done", "1");
                let rx_fixed = db_rep.backfill_reactions_from_ledger();
                if rx_fixed > 0 {
                    slog(
                        &core_chk,
                        format!("BACKFILLED reactions from ledger onto {rx_fixed} messages"),
                    );
                }
                db_rep.resume_fts5_after_bulk_sync();
                db_rep.shrink_memory();
            }
        })
        .await;
        if !core_res.check_session_guard(&guard) {
            return;
        }
        let _ = core_res.request_old_reactions_with_cooldown(false, std::time::Duration::ZERO);
        let _ = core_res.request_old_reactions_with_cooldown(true, std::time::Duration::ZERO);
        let n = core_res.resolve_unknown_senders(None, 1000).await;
        if n > 0 {
            slog(&core_res, format!("RESOLVED {n} unknown group member names"));
        }
        if core_res.check_session_guard(&guard) {
            core_res.emit("sync-postprocess-done", json!({}));
        }
    });
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Khoá định danh (ik) và thông tin bạn bè
// ---------------------------------------------------------------------------

fn base64_decode(s: &str) -> Vec<u8> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .unwrap_or_default()
}

fn load_ik(core: &AppCore) -> Result<Keypair, String> {
    if let Some(raw) = core.db.setting("sync_ik") {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            let pub_key = v
                .get("pub")
                .and_then(|x| x.as_str())
                .map(base64_decode)
                .unwrap_or_default();
            let priv_key = v
                .get("priv")
                .and_then(|x| x.as_str())
                .map(base64_decode)
                .unwrap_or_default();
            if pub_key.len() == 33 && priv_key.len() == 32 {
                return Ok(Keypair {
                    public_key: pub_key,
                    private_key: priv_key,
                });
            }
        }
    }
    let mut zp = Zproto::new().map_err(|e| e.to_string())?;
    let kp = zp.keypair().map_err(|e| e.to_string())?;
    let value = json!({
        "pub": core_sync::b64(&kp.public_key),
        "priv": core_sync::b64(&kp.private_key),
    })
    .to_string();
    core.db.set_setting("sync_ik", &value);
    Ok(kp)
}

fn new_keypair() -> Result<Keypair, String> {
    let mut zp = Zproto::new().map_err(|e| e.to_string())?;
    zp.keypair().map_err(|e| e.to_string())
}

fn device_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "Zalux".into())
}

async fn friend_info_map(core: &AppCore) -> HashMap<String, Friend> {
    let mut out = HashMap::new();
    let Ok(arr) = core.fetch_friends_raw(false).await else {
        return out;
    };
    for f in &arr {
        let uid = f.get("userId").and_then(|x| x.as_str()).unwrap_or("");
        let gid = f.get("globalId").and_then(|x| x.as_str()).unwrap_or("");
        if uid.is_empty() || gid.is_empty() {
            continue;
        }
        let name = f
            .get("displayName")
            .or_else(|| f.get("zaloName"))
            .and_then(|x| x.as_str())
            .unwrap_or(uid)
            .to_string();
        let ftype = f.get("type").and_then(|x| x.as_i64()).unwrap_or(0);
        let is_oa = crate::chat::friend_is_oa(f, &name, ftype);
        out.insert(
            gid.to_string(),
            Friend {
                uid: uid.to_string(),
                name,
                is_friend: !is_oa,
            },
        );
    }
    out
}

async fn my_global_id(core: &AppCore) -> String {
    let Ok(parts) = core.session_parts() else {
        return String::new();
    };
    let payload = json!({"avatar_size": 120, "imei": parts.imei});
    let Ok(v) = zalo_core::api::pc_get_with_cookies(
        &parts.ctx,
        &parts.secret,
        "https://tt-profile-wpa.chat.zalo.me",
        "/api/social/profile/me-v2",
        &payload,
        Some(&parts.cookies),
    )
    .await
    else {
        return String::new();
    };
    v.pointer("/data/profile/globalId")
        .or_else(|| v.pointer("/data/globalId"))
        .or_else(|| v.pointer("/profile/globalId"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

// ---------------------------------------------------------------------------
// Bắt đầu / huỷ / trạng thái
// ---------------------------------------------------------------------------

fn abort_start(core: &AppCore, msg: &str) {
    if let Ok(mut st) = core.sync.lock() {
        st.running = false;
        st.phase.clear();
        st.status = msg.to_string();
        st.clear_runtime_buffers();
    }
    core.db.shrink_memory();
    slog(core, format!("START ABORT {msg}"));
}

/// Reset toàn bộ state đồng bộ trong RAM khi đăng xuất hoặc chuyển tài khoản.
pub fn reset_state(core: &AppCore) {
    force_stop(core);
    if let Ok(mut st) = core.sync.lock() {
        *st = Inner::default();
    }
    if let Ok(mut q) = core.sync.queue.lock() {
        *q = None;
    }
}

/// Tự động chờ WS realtime sẵn sàng (tối đa 15s) rồi kích hoạt đồng bộ ban đầu
/// ngay sau khi đăng nhập QR (khi điện thoại tick đồng bộ hoặc tài khoản mới).
pub fn spawn_initial_sync(
    core: Arc<AppCore>,
    expected_uid: String,
    sync_type: i32,
    temp_key: Option<String>,
) {
    tokio::spawn(async move {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if core.current_uid().as_deref() != Some(expected_uid.as_str()) {
                return;
            }
            if core.ws_ready() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if core.current_uid().as_deref() != Some(expected_uid.as_str()) {
            return;
        }
        if !core.ws_ready() {
            slog(&core, "AUTO-START aborted: WS not ready after 15s");
            return;
        }
        // Chờ ngắn để `open_queues` gửi xong các lệnh mở queue ban đầu trên WS.
        tokio::time::sleep(Duration::from_millis(800)).await;
        if core.current_uid().as_deref() != Some(expected_uid.as_str()) {
            return;
        }
        let already_running = core.sync.lock().map(|s| s.running).unwrap_or(false);
        if already_running {
            return;
        }
        slog(
            &core,
            format!("AUTO-START initial sync after QR login (sync_type={sync_type})"),
        );
        if let Err(e) = start_with_options(&core, sync_type, temp_key).await {
            slog(&core, format!("AUTO-START err: {e}"));
        }
    });
}

pub async fn start(core: &Arc<AppCore>) -> Result<Value, String> {
    start_with_options(core, 0, None).await
}

/// Xoá watermark diff và chạy đồng bộ toàn bộ lại từ đầu (không áp trần 250 hội thoại).
pub async fn start_full(core: &Arc<AppCore>) -> Result<Value, String> {
    core.db.clear_sync_watermarks();
    start_with_mode(core, 0, None, true).await
}

pub async fn start_with_temp_key(
    core: &Arc<AppCore>,
    temp_key: Option<String>,
) -> Result<Value, String> {
    start_with_options(core, 0, temp_key).await
}

pub async fn start_with_options(
    core: &Arc<AppCore>,
    sync_type: i32,
    temp_key: Option<String>,
) -> Result<Value, String> {
    start_with_mode(core, sync_type, temp_key, false).await
}

async fn start_with_mode(
    core: &Arc<AppCore>,
    sync_type: i32,
    temp_key: Option<String>,
    full_mode: bool,
) -> Result<Value, String> {
    let guard = core.session_guard();
    let mgr = core.sync.clone();
    {
        let mut st = mgr.lock()?;
        if st.running {
            return Err("Đang đồng bộ rồi".into());
        }
        // Giữ chỗ ngay để hai lần bấm liên tiếp không cùng khởi động.
        mgr.reset_cancel();
        st.running = true;
        st.done = false;
        st.error = None;
        st.phase = "conversation".into();
        st.status = "Đang chuẩn bị đồng bộ…".into();
        touch(&mut st);
    }
    // Chờ tối đa 5s cho WS kết nối xong nếu người dùng vừa đăng nhập hoặc WS đang tự nối lại.
    {
        let wait_until = Instant::now() + Duration::from_secs(5);
        while !has_ws_out(core) && Instant::now() < wait_until {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        if !has_ws_out(core) {
            abort_start(core, "Chưa kết nối realtime, thử lại sau vài giây");
            return Err("Chưa kết nối realtime, thử lại sau vài giây".into());
        }
    }
    let ik = match load_ik(core) {
        Ok(v) => v,
        Err(e) => {
            abort_start(core, &e);
            return Err(e);
        }
    };
    let ek = match tokio::task::spawn_blocking(new_keypair).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            abort_start(core, &e);
            return Err(e);
        }
        Err(e) => {
            let e = e.to_string();
            abort_start(core, &e);
            return Err(e);
        }
    };

    let sync_id = core_sync::random_sync_id();
    let mut gmap = friend_info_map(core).await;
    let me_global = my_global_id(core).await;
    if !core.check_session_guard(&guard) {
        abort_start(core, "Phiên đã thay đổi");
        return Err("Phiên đã thay đổi".into());
    }
    if !me_global.is_empty() {
        core.db.set_setting("me_global", &me_global);
    }
    // Cloud/self: partition globalId của chính mình phải map về uid số.
    let me_uid = AppCore::lock(&core.ctx)
        .ok()
        .and_then(|c| c.uid.clone())
        .unwrap_or_default();
    if !me_global.is_empty() && !me_uid.is_empty() {
        gmap.entry(me_global.clone()).or_insert(Friend {
            uid: me_uid,
            name: String::new(),
            is_friend: false,
        });
    }
    if !gmap.is_empty() {
        let pairs: Vec<(String, String, String)> = gmap
            .iter()
            .map(|(gid, f)| (gid.clone(), f.uid.clone(), f.name.clone()))
            .collect();
        core.db.migrate_global_ids(&pairs, &me_global);
    }

    let temp_key_str = temp_key.unwrap_or_default();
    let (tx, rx) = mpsc::unbounded_channel::<core_sync::UploadBatch>();
    let (ussidx, run_gen) = {
        let mut st = mgr.lock()?;
        st.running = true;
        st.phase = "conversation".into();
        st.status = "Đang yêu cầu đồng bộ…".into();
        st.sync_id = sync_id.clone();
        st.ik = Some(ik.clone());
        st.ek = Some(ek.clone());
        st.record = None;
        st.convs.clear();
        st.batches = 0;
        st.messages = 0;
        st.page = 0;
        st.status_code = 0;
        st.done = false;
        st.error = None;
        st.oldest.clear();
        st.counts.clear();
        st.finished.clear();
        st.round_to.clear();
        st.gmap = gmap;
        st.me_global = me_global;
        st.round_last = None;
        st.round_seen.clear();
        st.sync_type = sync_type;
        st.temp_key = temp_key_str.clone();
        st.chunk_index = 0;
        st.last_chunk_done = None;
        st.sessions.clear();
        st.session_order.clear();
        st.pending_chunks.clear();
        st.total_chunks = 0;
        st.done_chunks = 0;
        st.reprepare_attempts = 0;
        st.watermarks = core.db.get_sync_watermarks();
        st.full_mode = full_mode;
        st.decode_failed_partitions.clear();
        st.final_convs_count = 0;
        st.final_finished_count = 0;
        st.last_emit = Some(Instant::now());
        st.retried_manual_fallback = false;
        st.ussidx += 1;
        st.run_gen = st.run_gen.wrapping_add(1).max(1);
        touch(&mut st);
        emit(core, &st);
        (st.ussidx - 1, st.run_gen)
    };
    {
        let core_p = core.clone();
        let sid_p = sync_id.clone();
        let _ = tokio::task::spawn_blocking(move || persist_active_sync_id(&core_p, &sid_p)).await;
    }
    slog(
        core,
        format!(
            "START ik={} ek={} sid={sync_id} sync_type={sync_type}",
            ik.public_key.len(),
            ek.public_key.len()
        ),
    );
    if let Ok(mut q) = mgr.queue.lock() {
        *q = Some(tx);
    }

    {
        let core2 = core.clone();
        let mgr2 = mgr.clone();
        tokio::spawn(async move {
            worker(core2, mgr2, rx).await;
        });
        let core3 = core.clone();
        let mgr3 = mgr.clone();
        tokio::spawn(async move {
            watchdog(core3, mgr3, run_gen).await;
        });
    }

    let body = core_sync::request_body_full(
        &sync_id,
        &ek.public_key,
        &ik.public_key,
        &device_name(),
        "conversation",
        0,
        &[core_sync::SyncQuery {
            partition: String::new(),
            from: 0,
            to: 9_007_199_254_740_991,
            limit: 2_147_483_647,
        }],
        ussidx,
        "req_sync_0",
        sync_type,
        &temp_key_str,
    );
    if let Err(e) = ws_send_with_reconnect(core, &mgr, core_sync::CMD_SYNC_REQUEST, 0, &body.to_string()).await {
        fail(core, &e);
        return Err(e);
    }
    let st = mgr.lock()?;
    Ok(progress_json(&st))
}

/// Nếu đồng bộ tự động sau QR (`sync_type == 1`) bị từ chối/lỗi/timeout ở phase
/// `"conversation"` trước khi nhận bất kỳ batch nào (`batches == 0`), thử lại
/// DUY NHẤT 1 lần với `sync_type = 0, temp_key = ""` (hiển thị xác nhận trên điện thoại).
fn try_retry_sync_type_zero(core: &AppCore, reason: &str) -> bool {
    let mgr = core.sync.clone();
    let (ik, old_sid) = {
        let Ok(mut st) = mgr.lock() else {
            return false;
        };
        if !st.running
            || st.sync_type != 1
            || st.phase != "conversation"
            || st.batches != 0
            || st.retried_manual_fallback
        {
            return false;
        }
        let Some(ik) = st.ik.clone() else {
            return false;
        };
        st.retried_manual_fallback = true;
        (ik, st.sync_id.clone())
    };

    let new_ek = match new_keypair() {
        Ok(kp) => kp,
        Err(e) => {
            slog(core, format!("RETRY sync_type=0 keypair err: {e}"));
            return false;
        }
    };

    if !old_sid.is_empty() {
        let rel = core_sync::release_body_with_reason(
            &old_sid,
            core_sync::RELEASE_ERROR,
            "req_sync_retry_rel",
        );
        let _ = core.ws_send(core_sync::CMD_SYNC_RELEASE, 0, &rel.to_string());
    }

    let new_sid = core_sync::random_sync_id();
    let ussidx = {
        let Ok(mut st) = mgr.lock() else {
            return false;
        };
        if !st.running {
            return true;
        }
        st.sync_type = 0;
        st.temp_key.clear();
        st.sync_id = new_sid.clone();
        st.ek = Some(new_ek.clone());
        st.record = None;
        st.status_code = 0;
        st.round_last = None;
        st.round_seen.clear();
        st.status = "Đang thử lại đồng bộ (chờ xác nhận trên điện thoại)…".into();
        st.ussidx += 1;
        touch(&mut st);
        emit(core, &st);
        st.ussidx - 1
    };

    slog(
        core,
        format!(
            "RETRY sync_type=0 fallback (reason={reason}) old_sid={old_sid} new_sid={new_sid}"
        ),
    );
    let body = core_sync::request_body_full(
        &new_sid,
        &new_ek.public_key,
        &ik.public_key,
        &device_name(),
        "conversation",
        0,
        &[core_sync::SyncQuery {
            partition: String::new(),
            from: 0,
            to: 9_007_199_254_740_991,
            limit: 2_147_483_647,
        }],
        ussidx,
        "req_sync_retry0",
        0,
        "",
    );
    if let Err(e) = core.ws_send(core_sync::CMD_SYNC_REQUEST, 0, &body.to_string()) {
        slog(core, format!("RETRY sync_type=0 ws_send err: {e}"));
        return false;
    }
    true
}

pub async fn cancel(core: &AppCore) -> Result<(), String> {
    let mgr = core.sync.clone();
    // 1. Bật cờ huỷ lock-free + đánh thức mọi tác vụ tải/ghi TRƯỚC khi đụng DB (`< 1ms`).
    mgr.signal_cancel();
    let (sids, running) = {
        let mut st = mgr.lock()?;
        if !st.running {
            return Ok(());
        }
        let sids = collect_unreleased_sids(&mut st);
        st.running = false;
        st.done = true;
        st.phase.clear();
        st.status = "Đã huỷ đồng bộ".into();
        st.clear_runtime_buffers();
        emit(core, &st);
        (sids, true)
    };
    if let Ok(mut q) = mgr.queue.lock() {
        *q = None;
    }
    if !running {
        return Ok(());
    }
    slog(core, "CANCELLED");
    // 2. Gửi gói WS `RELEASE_USER_CANCEL` và ghi cờ `initial_sync_done = skipped` ở nền
    //    (không bao giờ chặn thao tác bấm Huỷ của người dùng, và KHÔNG chạy `ANALYZE`/FTS5 ngay lúc huỷ).
    release_sids_list(core, sids, core_sync::RELEASE_USER_CANCEL, "req_sync_cancel");
    let db_skip = core.db.clone();
    tokio::task::spawn_blocking(move || {
        if db_skip.setting("initial_sync_done").is_none() {
            db_skip.set_setting("initial_sync_done", "skipped");
        }
        db_skip.shrink_memory();
    });
    Ok(())
}

pub fn status(mgr: &SyncManager) -> Result<Value, String> {
    let st = mgr.lock()?;
    Ok(progress_json(&st))
}

/// Dừng ngay khi đăng xuất / xoá dữ liệu (tuyệt đối KHÔNG chạy `ANALYZE`/FTS5 trên DB sắp đóng/xoá).
pub fn force_stop(core: &AppCore) -> bool {
    let mgr = core.sync.clone();
    mgr.signal_cancel();
    let sids = {
        let Ok(mut st) = mgr.lock() else { return false };
        if !st.running {
            return false;
        }
        let sids = collect_unreleased_sids(&mut st);
        st.running = false;
        st.done = true;
        st.phase.clear();
        st.status = "Đã dừng đồng bộ".into();
        st.clear_runtime_buffers();
        emit(core, &st);
        sids
    };
    if let Ok(mut q) = mgr.queue.lock() {
        *q = None;
    }
    // Gửi ngay các khung `CMD_SYNC_RELEASE` qua kênh WS không chặn (0ms), rồi đẩy phần ghi SQLite/log
    // ra luồng nền để không bao giờ chặn luồng UI chính khi đóng ứng dụng.
    let len = sids.len();
    for (i, sid) in sids.into_iter().enumerate() {
        if sid.is_empty() {
            continue;
        }
        let reason = if i + 1 == len {
            core_sync::RELEASE_USER_CANCEL
        } else {
            core_sync::RELEASE_OUTDATED
        };
        let req_id = if i + 1 == len {
            "req_sync_logout".to_string()
        } else {
            format!("req_sync_logout_old_{i}")
        };
        let body = core_sync::release_body_with_reason(&sid, reason, &req_id);
        let _ = core.ws_send(core_sync::CMD_SYNC_RELEASE, 0, &body.to_string());
    }
    let core_bg = core.clone();
    let _ = std::thread::Builder::new()
        .name("sync-force-stop-cleanup".into())
        .spawn(move || {
            clear_persisted_sync_ids(&core_bg);
            slog(&core_bg, "FORCE STOP");
        });
    true
}

// ---------------------------------------------------------------------------
// Sự kiện WS
// ---------------------------------------------------------------------------

/// Gọi từ vòng lặp WS cho mỗi event; chỉ xử lý control `transfer_sync2`.
pub fn handle_ws_event(core: &AppCore, v: &Value) {
    let req_id = v
        .pointer("/data/reqId")
        .or_else(|| v.get("reqId"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    if req_id.starts_with("req_sync_") {
        let err = v.get("error_code").and_then(|x| x.as_i64()).unwrap_or(0);
        let msg = v.get("error_message").and_then(|x| x.as_str()).unwrap_or("");
        slog(core, format!("RPC {req_id} err={err} msg={msg}"));
        if let Ok(mut w) = core.sync.rpc_ack_waiters.lock() {
            if let Some(tx) = w.remove(req_id) {
                let _ = tx.send((err, msg.to_string()));
            }
        }
        if err != 0 && req_id.starts_with("req_sync_msg_") {
            let already_synced_bulk = core
                .sync
                .lock()
                .map(|st| st.running && st.chunk_index > 0 && st.messages > 0 && st.finished.len() >= 100)
                .unwrap_or(false);
            if already_synced_bulk {
                complete_synced_so_far(core, &format!("rpc_err_{err}"));
                return;
            }
        }
    }
    let Some(controls) = v.pointer("/data/controls").and_then(|x| x.as_array()) else {
        return;
    };
    let mgr = core.sync.clone();
    for control in controls {
        let Some((act, data)) = core_sync::parse_transfer_control(control) else {
            continue;
        };
        match act.as_str() {
            "transfer_status" => {
                let sid = data.get("syncId").and_then(|x| x.as_str()).unwrap_or("");
                let status = data.get("status").and_then(|x| x.as_i64()).unwrap_or(0);
                let (matched, has_bulk_progress) = {
                    let Ok(mut st) = mgr.lock() else { return };
                    let is_known = st.sync_id == sid || st.sessions.contains_key(sid);
                    if !is_known {
                        (false, false)
                    } else {
                        st.status_code = status;
                        if let Some(sess) = st.sessions.get_mut(sid) {
                            sess.status_code = status;
                            if status == 4 {
                                sess.last_activity = Instant::now();
                            }
                        }
                        touch(&mut st);
                        let bulk = st.phase == "message"
                            && st.messages > 0
                            && (st.done_chunks > 0 || st.finished.len() >= 25);
                        (true, bulk)
                    }
                };
                if !matched {
                    if !matches!(status, 6..=10) {
                        release_unknown_orphan_sid(core, sid);
                    }
                    continue;
                }
                slog(core, format!("STATUS sid={sid} status={status}"));
                match status {
                    1 => set_status(core, "Điện thoại đang hoạt động"),
                    2 => set_status(core, "Điện thoại đang rảnh"),
                    3 => set_status(core, "Chờ xác nhận trên điện thoại…"),
                    4 => set_status(core, "Điện thoại đã đồng ý, đang chuẩn bị dữ liệu…"),
                    5 => set_status(core, "Đang nhận dữ liệu…"),
                    6 => {
                        if has_bulk_progress {
                            complete_synced_so_far(core, "status_6_after_bulk");
                        } else if !try_retry_sync_type_zero(core, "status=6") {
                            fail(core, "Điện thoại từ chối đồng bộ");
                        }
                    }
                    7 => {
                        if has_bulk_progress {
                            complete_synced_so_far(core, "status_7_after_bulk");
                        } else {
                            fail(core, "Đã huỷ trên điện thoại");
                        }
                    }
                    8 => {
                        if has_bulk_progress {
                            complete_synced_so_far(core, "status_8_after_bulk");
                        } else {
                            fail(core, "Điện thoại đang bận");
                        }
                    }
                    9 => fail(core, "Điện thoại hết dung lượng"),
                    10 => fail(core, "Điện thoại đã đăng xuất"),
                    other => {
                        slog(core, format!("STATUS sid={sid} unknown status={other}"));
                    }
                }
            }
            "upload_batch" => {
                let sid = data.get("syncId").and_then(|x| x.as_str()).unwrap_or("");
                let batch = core_sync::parse_upload_batch(&data);
                {
                    let Ok(mut st) = mgr.lock() else { return };
                    let is_known = st.sync_id == sid || st.sessions.contains_key(sid);
                    if !is_known || !st.running {
                        drop(st);
                        release_unknown_orphan_sid(core, sid);
                        continue;
                    }
                    touch(&mut st);
                    if let Some(sess) = st.sessions.get_mut(sid) {
                        sess.last_activity = Instant::now();
                        sess.queued_batches = sess.queued_batches.saturating_add(1);
                        if batch.is_last {
                            sess.received_last = true;
                        }
                    }
                }
                slog(
                    core,
                    format!(
                        "BATCH sid={sid} type={} idx={} last={} err={} url={}",
                        batch.batch_type,
                        batch.idx,
                        batch.is_last,
                        batch.err,
                        if batch.msg_url.is_empty() {
                            "no"
                        } else {
                            "yes"
                        }
                    ),
                );
                if let Ok(q) = mgr.queue.lock() {
                    if let Some(tx) = q.as_ref() {
                        let _ = tx.send(batch);
                    }
                }
            }
            other => {
                let running = mgr.lock().map(|s| s.running).unwrap_or(false);
                if !running {
                    slog(core, format!("WS transfer_sync2 idle act={other}"));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Worker xử lý batch (tuần tự để metadata đến trước message)
// ---------------------------------------------------------------------------


fn finish_queued_batch(mgr: &Arc<SyncManager>, sid: &str) {
    if let Ok(mut st) = mgr.lock() {
        if let Some(sess) = st.sessions.get_mut(sid) {
            sess.queued_batches = sess.queued_batches.saturating_sub(1);
            sess.last_activity = Instant::now();
        }
    }
}

fn mark_batch(core: &AppCore, mgr: &Arc<SyncManager>, batch: &core_sync::UploadBatch) {
    if let Ok(mut st) = mgr.lock() {
        if let Some(sess) = st.sessions.get_mut(&batch.sync_id) {
            sess.round_seen.insert(batch.idx);
            sess.queued_batches = sess.queued_batches.saturating_sub(1);
            sess.last_activity = Instant::now();
            if batch.is_last {
                sess.round_last = Some(batch.idx);
                sess.received_last = true;
            }
        } else {
            st.round_seen.insert(batch.idx);
            if batch.is_last {
                st.round_last = Some(batch.idx);
            }
        }
        emit_throttled(core, &mut st);
    }
}

/// Chỉ kết thúc vòng/phiên khi đã xử lý đủ mọi idx `0..=last` của đúng `sync_id`.
/// Server có thể gửi batch `is_last` trước các batch khác hoặc xen kẽ nhiều `syncId`.
async fn maybe_finish_round(
    core: &Arc<AppCore>,
    mgr: &Arc<SyncManager>,
    sid: &str,
) -> Result<(), String> {
    let (phase, ready, conv_sid) = {
        let st = mgr.lock()?;
        if st.phase == "conversation" {
            let ready = st
                .round_last
                .map(|last| (0..=last).all(|i| st.round_seen.contains(&i)))
                .unwrap_or(false);
            (st.phase.clone(), ready, st.sync_id.clone())
        } else if st.phase == "message" {
            let ready = st
                .sessions
                .get(sid)
                .map(|s| {
                    !s.done
                        && s.round_last
                            .map(|last| (0..=last).all(|i| s.round_seen.contains(&i)))
                            .unwrap_or(false)
                })
                .unwrap_or(false);
            (st.phase.clone(), ready, sid.to_string())
        } else {
            (st.phase.clone(), false, String::new())
        }
    };
    if !ready {
        return Ok(());
    }
    if phase == "conversation" {
        let body = core_sync::release_body(&conv_sid, "req_sync_conv_done");
        let _ = core.ws_send(core_sync::CMD_SYNC_RELEASE, 0, &body.to_string());
        let (raw_len, capped_len, full_mode) = {
            let mut st = mgr.lock()?;
            let before = st.convs.len();
            let fm = st.full_mode;
            cap_recent_conversations(&mut st.convs, MAX_SYNC_CONVS, fm);
            (before, st.convs.len(), fm)
        };
        slog(
            core,
            format!("CONVERSATION DONE convs={raw_len} capped={capped_len} full_mode={full_mode}"),
        );
        start_message_pipeline(core, mgr).await?;
    } else if phase == "message" {
        on_message_session_finished(core, mgr, sid).await?;
    }
    Ok(())
}

fn is_active_sync_id(st: &Inner, sid: &str) -> bool {
    if sid.is_empty() {
        return true;
    }
    if st.phase == "conversation" {
        st.sync_id == sid
    } else {
        st.sessions.contains_key(sid)
    }
}

fn has_record_for(st: &Inner, sid: &str) -> bool {
    if let Some(sess) = st.sessions.get(sid) {
        sess.record.is_some()
    } else {
        st.record.is_some()
    }
}

fn already_seen_for(st: &Inner, sid: &str, idx: i64) -> bool {
    if let Some(sess) = st.sessions.get(sid) {
        sess.round_seen.contains(&idx)
    } else {
        st.round_seen.contains(&idx)
    }
}

/// Số batch tối đa được tải trước (prefetch HTTP song song) trong lúc worker đang giải mã/ghi SQLite.
const MAX_PREFETCH_DOWNLOADS: usize = 3;

type DownloadTask = tokio::task::JoinHandle<Result<Vec<u8>, String>>;

struct QueuedBatch {
    batch: core_sync::UploadBatch,
    dl: Option<DownloadTask>,
}

impl Drop for QueuedBatch {
    fn drop(&mut self) {
        if let Some(h) = self.dl.take() {
            h.abort();
        }
    }
}

fn spawn_prefetch_download(batch: &core_sync::UploadBatch) -> Option<DownloadTask> {
    if batch.err != 0 || batch.msg_url.is_empty() {
        return None;
    }
    let url = batch.msg_url.clone();
    Some(tokio::spawn(async move {
        core_sync::download(&url).await.map_err(|e| e.to_string())
    }))
}

fn enqueue_prefetched_burst(
    core: &Arc<AppCore>,
    mgr: &Arc<SyncManager>,
    rx: &mut mpsc::UnboundedReceiver<core_sync::UploadBatch>,
    prefetched: &mut VecDeque<QueuedBatch>,
) -> bool {
    while prefetched.len() < MAX_PREFETCH_DOWNLOADS {
        match rx.try_recv() {
            Ok(batch) => {
                let (valid, seen) = mgr
                    .lock()
                    .map(|s| (is_active_sync_id(&s, &batch.sync_id), already_seen_for(&s, &batch.sync_id, batch.idx)))
                    .unwrap_or((false, false));
                if !valid {
                    finish_queued_batch(mgr, &batch.sync_id);
                    slog(core, format!("SKIP stale batch sync_id={}", batch.sync_id));
                    continue;
                }
                if seen {
                    finish_queued_batch(mgr, &batch.sync_id);
                    slog(
                        core,
                        format!("SKIP duplicate batch sid={} idx={}", batch.sync_id, batch.idx),
                    );
                    continue;
                }
                let dl = spawn_prefetch_download(&batch);
                prefetched.push_back(QueuedBatch { batch, dl });
            }
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => return false,
        }
    }
    true
}

async fn worker(
    core: Arc<AppCore>,
    mgr: Arc<SyncManager>,
    mut rx: mpsc::UnboundedReceiver<core_sync::UploadBatch>,
) {
    // Server có thể gửi batch tin nhắn (type 1) TRƯỚC batch metadata (type 2) trên từng syncId;
    // giữ lại theo từng syncId rồi giải mã ngay khi syncId đó có session record.
    // Trong khi worker giải mã + ghi SQLite cho batch hiện tại, tới `MAX_PREFETCH_DOWNLOADS` batch
    // kế tiếp đã được tải song song từ CDN để loại bỏ thời gian chờ mạng tuần tự.
    let mut prefetched: VecDeque<QueuedBatch> = VecDeque::new();
    let mut deferred: Vec<(QueuedBatch, Instant)> = Vec::new();
    let mut channel_open = true;
    loop {
        if mgr.is_cancelled() {
            // `Drop` của `QueuedBatch` tự động gọi `.abort()` lên toàn bộ HTTP prefetch đang bay.
            prefetched.clear();
            deferred.clear();
            return;
        }
        if channel_open {
            channel_open = enqueue_prefetched_burst(&core, &mgr, &mut rx, &mut prefetched);
        }

        let ready_idx = mgr.lock().ok().and_then(|st| {
            deferred.retain(|(q, _)| is_active_sync_id(&st, &q.batch.sync_id));
            deferred
                .iter()
                .position(|(q, _)| has_record_for(&st, &q.batch.sync_id))
        });
        if let Some(pos) = ready_idx {
            let mut q = deferred.remove(pos).0;
            slog(
                &core,
                format!("RETRY deferred batch sid={} idx={}", q.batch.sync_id, q.batch.idx),
            );
            if let Err(e) = process_batch(&core, &mgr, q.batch.clone(), q.dl.take()).await {
                if try_retry_sync_type_zero(&core, &format!("deferred_batch_err: {e}")) {
                    continue;
                }
                fail(&core, &e);
                return;
            }
            mark_batch(&core, &mgr, &q.batch);
            if let Err(e) = maybe_finish_round(&core, &mgr, &q.batch.sync_id).await {
                fail(&core, &e);
                return;
            }
            continue;
        }

        if let Some(mut q) = prefetched.pop_front() {
            if channel_open {
                channel_open = enqueue_prefetched_burst(&core, &mgr, &mut rx, &mut prefetched);
            }
            let (valid, seen, have_record) = mgr
                .lock()
                .map(|s| {
                    (
                        is_active_sync_id(&s, &q.batch.sync_id),
                        already_seen_for(&s, &q.batch.sync_id, q.batch.idx),
                        has_record_for(&s, &q.batch.sync_id),
                    )
                })
                .unwrap_or((false, false, false));
            if !valid {
                finish_queued_batch(&mgr, &q.batch.sync_id);
                slog(&core, format!("SKIP stale batch sync_id={}", q.batch.sync_id));
                continue;
            }
            if seen {
                finish_queued_batch(&mgr, &q.batch.sync_id);
                slog(
                    &core,
                    format!("SKIP duplicate batch sid={} idx={}", q.batch.sync_id, q.batch.idx),
                );
                continue;
            }
            let need_record = q.batch.batch_type == core_sync::BATCH_MESSAGE && !have_record;
            if need_record {
                slog(
                    &core,
                    format!(
                        "DEFER message batch sid={} idx={} (chưa có metadata)",
                        q.batch.sync_id, q.batch.idx
                    ),
                );
                deferred.push((q, Instant::now()));
                continue;
            }
            if let Err(e) = process_batch(&core, &mgr, q.batch.clone(), q.dl.take()).await {
                if try_retry_sync_type_zero(&core, &format!("batch_err: {e}")) {
                    continue;
                }
                fail(&core, &e);
                return;
            }
            mark_batch(&core, &mgr, &q.batch);
            if let Err(e) = maybe_finish_round(&core, &mgr, &q.batch.sync_id).await {
                fail(&core, &e);
                return;
            }
            continue;
        }

        if !channel_open {
            return;
        }

        let recv_res = tokio::select! {
            biased;
            _ = mgr.cancel_notify.notified() => {
                prefetched.clear();
                deferred.clear();
                return;
            }
            r = tokio::time::timeout(Duration::from_secs(2), rx.recv()) => r,
        };
        match recv_res {
            Ok(Some(batch)) => {
                let (valid, seen) = mgr
                    .lock()
                    .map(|s| (is_active_sync_id(&s, &batch.sync_id), already_seen_for(&s, &batch.sync_id, batch.idx)))
                    .unwrap_or((false, false));
                if !valid {
                    finish_queued_batch(&mgr, &batch.sync_id);
                    slog(&core, format!("SKIP stale batch sync_id={}", batch.sync_id));
                    continue;
                }
                if seen {
                    finish_queued_batch(&mgr, &batch.sync_id);
                    slog(
                        &core,
                        format!("SKIP duplicate batch sid={} idx={}", batch.sync_id, batch.idx),
                    );
                    continue;
                }
                let dl = spawn_prefetch_download(&batch);
                prefetched.push_back(QueuedBatch { batch, dl });
                continue;
            }
            Ok(None) => return,
            Err(_) => {}
        }
        if let Some((_, t)) = deferred.first() {
            if t.elapsed() > Duration::from_secs(30) {
                fail(
                    &core,
                    "Không nhận được metadata của phiên đồng bộ — thử lại.",
                );
                return;
            }
        }
        let running = mgr.lock().map(|s| s.running).unwrap_or(false);
        if !running {
            return;
        }
    }
}

async fn watchdog(core: Arc<AppCore>, mgr: Arc<SyncManager>, expected_gen: u64) {
    let mut tracked_sid = String::new();
    let mut tracked_batches: u64 = 0;
    let mut wakeup_count: u32 = 0;
    let mut last_wakeup: Option<Instant> = None;
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let (running, status_code, idle, sid, batches, can_finish_partial) = {
            let Ok(st) = mgr.lock() else { return };
            if !st.running || st.run_gen != expected_gen {
                return;
            }
            let idle = st.last_activity.map(|t| t.elapsed()).unwrap_or_default();
            let active_sid = if st.phase == "message" {
                st.session_order
                    .iter()
                    .find(|s| st.sessions.get(*s).map(|x| !x.done).unwrap_or(false))
                    .cloned()
                    .unwrap_or_else(|| st.sync_id.clone())
            } else {
                st.sync_id.clone()
            };
            (
                st.running,
                st.status_code,
                idle,
                active_sid,
                st.batches,
                st.phase == "message"
                    && st.messages > 0
                    && (st.done_chunks > 0 || st.finished.len() >= 25),
            )
        };
        if !running {
            return;
        }
        if reprepare_stalled_sessions(&core, &mgr).await {
            tracked_sid.clear();
            wakeup_count = 0;
            last_wakeup = None;
            continue;
        }
        if can_finish_partial && idle.as_secs() >= 75 {
            complete_synced_so_far(&core, "tail_chunk_idle");
            return;
        }
        if sid != tracked_sid || batches != tracked_batches {
            tracked_sid = sid.clone();
            tracked_batches = batches;
            wakeup_count = 0;
            last_wakeup = None;
        }
        // Khi điện thoại chuyển sang `Idle` (status 2) hoặc tạm im >= 45s lúc đang đồng bộ,
        // gửi định kỳ `cmd 0x0250` (`REQUEST_MOBILE_WAKE_UP`) đánh thức điện thoại (tối đa 4 lần/sync_id).
        let wakeup_due = last_wakeup
            .map(|t| t.elapsed() >= Duration::from_secs(WAKEUP_INTERVAL_SECS))
            .unwrap_or(true);
        if (status_code == 2 || idle.as_secs() >= WAKEUP_INTERVAL_SECS)
            && status_code != 3
            && !sid.is_empty()
            && wakeup_count < MAX_WAKEUPS_PER_SYNC_ID
            && wakeup_due
        {
            wakeup_count += 1;
            last_wakeup = Some(Instant::now());
            let req_id = format!("req_sync_wakeup_{wakeup_count}");
            let body = core_sync::wakeup_body(&sid, &req_id);
            let _ = core.ws_send(core_sync::CMD_SYNC_WAKEUP, 0, &body.to_string());
            slog(
                &core,
                format!(
                    "SEND mobile wakeup (0x0250) #{wakeup_count}/{MAX_WAKEUPS_PER_SYNC_ID} sid={sid} idle={}s status={status_code}",
                    idle.as_secs()
                ),
            );
        }
        let limit = match status_code {
            3 => IDLE_TIMEOUT_CONFIRM_SECS,
            4 => IDLE_TIMEOUT_PREPARING_SECS,
            2 => IDLE_TIMEOUT_MOBILE_IDLE_SECS,
            _ => IDLE_TIMEOUT_SECS,
        };
        if idle.as_secs() > limit {
            if try_retry_sync_type_zero(&core, "timeout") {
                tracked_sid.clear();
                wakeup_count = 0;
                last_wakeup = None;
                continue;
            }
            fail(
                &core,
                "Điện thoại không phản hồi (ứng dụng Zalo trên điện thoại có thể đã bị đóng). Thử lại.",
            );
            return;
        }
    }
}

/// Trần tối đa cho 1 blob đồng bộ tải từ CDN (64 MiB) và 1 chunk sau giải nén zstd (32 MiB).
const MAX_SYNC_BLOB_BYTES: usize = 64 * 1024 * 1024;
const MAX_DECOMPRESSED_CHUNK_BYTES: usize = 32 * 1024 * 1024;
const MAX_DECOMPRESSED_BATCH_BYTES: usize = 64 * 1024 * 1024;

/// Tách dải chỉ số `(start, end)` của các chunk `[u32 LE len][payload]` ngay trên `&blob`
/// mà không sao chép ra `Vec<Vec<u8>>` trung gian.
fn split_chunk_ranges(buf: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 4 <= buf.len() {
        let n = u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) as usize;
        if n == 0 || off + 4 + n > buf.len() {
            break;
        }
        out.push((off + 4, off + 4 + n));
        off += 4 + n;
    }
    out
}

/// Đọc trước `Frame_Content_Size` (nếu có) trong header khung zstd (`0xFD2FB528`) để từ chối
/// tức thì các gói nén dị thường khai báo kích thước giải nén vượt trần 32 MiB trước khi cấp phát RAM.
fn zstd_declared_content_size(frame: &[u8]) -> Option<u64> {
    if frame.len() < 5 || frame[..4] != [0x28, 0xB5, 0x2F, 0xFD] {
        return None;
    }
    let fhd = frame[4];
    let fcs_flag = fhd >> 6;
    let single_segment = (fhd & 0x20) != 0;
    let dict_id_flag = fhd & 0x03;
    let win_len = if single_segment { 0usize } else { 1usize };
    let dict_len = match dict_id_flag {
        0 => 0usize,
        1 => 1usize,
        2 => 2usize,
        _ => 4usize,
    };
    let fcs_off = 5 + win_len + dict_len;
    match fcs_flag {
        0 if single_segment => frame.get(fcs_off).map(|&b| b as u64),
        0 => None,
        1 => {
            let b = frame.get(fcs_off..fcs_off + 2)?;
            Some(u16::from_le_bytes([b[0], b[1]]) as u64 + 256)
        }
        2 => {
            let b = frame.get(fcs_off..fcs_off + 4)?;
            Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as u64)
        }
        _ => {
            let b = frame.get(fcs_off..fcs_off + 8)?;
            Some(u64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ]))
        }
    }
}

fn decompress_bounded(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() > MAX_DECOMPRESSED_CHUNK_BYTES {
        return Err(format!(
            "sync zstd chunk nén quá lớn ({} B)",
            data.len()
        ));
    }
    if let Some(declared) = zstd_declared_content_size(data) {
        if declared > MAX_DECOMPRESSED_CHUNK_BYTES as u64 {
            return Err(format!(
                "sync zstd khai báo kích thước giải nén vượt trần 32 MiB ({declared} B)"
            ));
        }
    }
    let plain = core_sync::decompress(data).map_err(|e| e.to_string())?;
    if plain.len() > MAX_DECOMPRESSED_CHUNK_BYTES {
        return Err(format!(
            "sync zstd giải nén vượt trần 32 MiB ({} B)",
            plain.len()
        ));
    }
    Ok(plain)
}

fn record_decode_failed_batch(mgr: &Arc<SyncManager>, batch: &core_sync::UploadBatch) {
    let Ok(mut st) = mgr.lock() else { return };
    if !batch.scopes.is_empty() {
        for sc in &batch.scopes {
            let key = normalize_partition(&sc.partition);
            if !key.is_empty() && key != "0" {
                st.decode_failed_partitions.insert(key);
            }
        }
    } else if let Some(keys) = st
        .sessions
        .get(&batch.sync_id)
        .map(|s| s.round_to.keys().cloned().collect::<Vec<_>>())
    {
        for key in keys {
            st.decode_failed_partitions.insert(key);
        }
    }
}

type PreparedPartition = (
    String,
    String,
    usize,
    Option<i64>,
    Option<i64>,
    Vec<crate::db::SyncMsgRow>,
    Option<crate::db::SyncConvUpdate>,
);

struct DecodedBatch {
    new_record: Option<Vec<u8>>,
    new_convs: Vec<Conversation>,
    prepared: Vec<PreparedPartition>,
    proto_errors: Vec<String>,
}

async fn process_batch(
    core: &Arc<AppCore>,
    mgr: &Arc<SyncManager>,
    batch: core_sync::UploadBatch,
    prefetched_dl: Option<DownloadTask>,
) -> Result<(), String> {
    if batch.err != 0 {
        return Err(format!("server báo lỗi {}", batch.err));
    }
    if batch.msg_url.is_empty() || mgr.is_cancelled() {
        return Ok(());
    }
    let guard = core.session_guard();
    let uid_0 = guard.uid.clone();

    let blob = match prefetched_dl {
        Some(mut dl) => {
            tokio::select! {
                biased;
                _ = mgr.cancel_notify.notified() => {
                    dl.abort();
                    return Ok(());
                }
                res = &mut dl => res.map_err(|e| format!("prefetch join: {e}"))??,
            }
        }
        None => {
            tokio::select! {
                biased;
                _ = mgr.cancel_notify.notified() => {
                    return Ok(());
                }
                res = core_sync::download(&batch.msg_url) => res.map_err(|e| e.to_string())?,
            }
        }
    };
    if mgr.is_cancelled() || !core.check_session_guard(&guard) {
        return Ok(());
    }
    if blob.len() > MAX_SYNC_BLOB_BYTES {
        return Err(format!(
            "sync blob vượt giới hạn an toàn 64 MiB ({} B)",
            blob.len()
        ));
    }
    let chunk_ranges = split_chunk_ranges(&blob);
    slog(
        core,
        format!("DOWNLOAD bytes={} chunks={}", blob.len(), chunk_ranges.len()),
    );

    let (phase, ik, ek, record, gmap, me_global) = {
        let st = mgr.lock()?;
        if !st.running {
            return Ok(());
        }
        let (ek_opt, rec_opt) = if let Some(sess) = st.sessions.get(&batch.sync_id) {
            (Some(sess.ek.clone()), sess.record.clone())
        } else {
            (st.ek.clone(), st.record.clone())
        };
        (
            st.phase.clone(),
            st.ik.clone().ok_or("thiếu ik")?,
            ek_opt.ok_or("thiếu ek")?,
            rec_opt,
            st.gmap.clone(),
            st.me_global.clone(),
        )
    };

    let is_conv_phase = phase == "conversation";
    let ik_pub = ik.public_key.clone();
    let ik_priv = ik.private_key.clone();
    let ek_priv = ek.private_key.clone();
    let batch_type = batch.batch_type;
    let me_uid = uid_0.clone();
    // Chỉ chuyển `gmap` vào `spawn_blocking` khi ở phase `message` để không clone thừa
    // và giải phóng ngay từng `plain` sau khi parse protobuf (0ms chặn luồng Tokio async).
    let (conv_gmap, msg_parse_ctx) = if is_conv_phase {
        (Some(gmap), None)
    } else {
        (None, Some((gmap, me_global.clone(), me_uid.clone())))
    };
    let cancel_dec = mgr.cancel_flag.clone();
    let dec = tokio::task::spawn_blocking(move || -> Result<DecodedBatch, String> {
        let mut zp = Zproto::new().map_err(|e| e.to_string())?;
        let mut rec = record;
        let mut total_plain_bytes = 0usize;
        let mut new_convs: Vec<Conversation> = Vec::new();
        let mut prepared: Vec<PreparedPartition> = Vec::new();
        let mut proto_errors: Vec<String> = Vec::new();
        for (start, end) in chunk_ranges {
            if cancel_dec.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            let chunk = &blob[start..end];
            let plain = if batch_type == core_sync::BATCH_METADATA {
                let m = zp
                    .decrypt_metadata(chunk, &ik_pub, &ik_priv, &ek_priv)
                    .map_err(|e| e.to_string())?;
                rec = Some(m.session_record);
                decompress_bounded(&m.plaintext)?
            } else {
                let rec_ref = rec
                    .as_ref()
                    .ok_or_else(|| "chưa có session record".to_string())?;
                let decrypted = zp
                    .decrypt_message(chunk, rec_ref)
                    .map_err(|e| e.to_string())?;
                decompress_bounded(&decrypted)?
            };
            total_plain_bytes = total_plain_bytes.saturating_add(plain.len());
            if total_plain_bytes > MAX_DECOMPRESSED_BATCH_BYTES {
                drop(plain);
                drop(blob);
                return Err(format!(
                    "tổng dữ liệu giải nén của batch vượt 64 MiB ({total_plain_bytes} B)"
                ));
            }
            if is_conv_phase {
                if let Ok(c_chunk) = proto::parse_conversation_chunk(&plain) {
                    for c in c_chunk.conversations {
                        if !c.conv_id.is_empty() {
                            new_convs.push(c);
                        }
                    }
                }
            } else if let Some((ref gmap_ref, ref me_g_ref, ref me_u_ref)) = msg_parse_ctx {
                match proto::parse_message_chunk(&plain) {
                    Ok(m_chunk) => {
                        for part in m_chunk.partitions {
                            let msg_len = part.messages.len();
                            let min_ts = part.messages.iter().map(|m| m.timestamp as i64).min();
                            let max_ts = part.messages.iter().map(|m| m.timestamp as i64).max();
                            if let Some((thread, rows, conv_upd)) =
                                prepare_partition_batch(&part, gmap_ref, me_g_ref, me_u_ref)
                            {
                                prepared.push((
                                    part.id, thread, msg_len, min_ts, max_ts, rows, conv_upd,
                                ));
                            }
                        }
                    }
                    Err(e) => proto_errors.push(e.to_string()),
                }
            }
            drop(plain);
        }
        drop(blob);
        Ok(DecodedBatch {
            new_record: rec,
            new_convs,
            prepared,
            proto_errors,
        })
    })
    .await
    .map_err(|e| e.to_string())?;

    let decoded = match dec {
        Ok(d) => d,
        Err(e) => {
            if phase == "message" {
                record_decode_failed_batch(mgr, &batch);
            }
            return Err(e);
        }
    };
    if !core.check_session_guard(&guard) {
        return Ok(());
    }
    if let Some(rec) = decoded.new_record {
        if let Ok(mut st) = mgr.lock() {
            if let Some(sess) = st.sessions.get_mut(&batch.sync_id) {
                sess.record = Some(rec);
            } else {
                st.record = Some(rec);
            }
        }
    }

    let mut saved: u64 = 0;
    let new_convs = decoded.new_convs;
    if !is_conv_phase {
        if !decoded.proto_errors.is_empty() {
            for e in &decoded.proto_errors {
                slog(
                    core,
                    format!(
                        "PROTO DECODE ERR sid={} idx={}: {e}",
                        batch.sync_id, batch.idx
                    ),
                );
            }
            record_decode_failed_batch(mgr, &batch);
        }
        let prepared = decoded.prepared;
        if !prepared.is_empty() {
            let db = core.db.clone();
            let core_chk = core.clone();
            let guard_chk = guard.clone();
            let cancel_db = mgr.cancel_flag.clone();
            let results = tokio::task::spawn_blocking(move || {
                let mut out = Vec::with_capacity(prepared.len());
                let mut wm_batch = Vec::with_capacity(prepared.len());
                for (part_id, thread, msg_len, min_ts, max_ts, rows, conv_upd) in prepared {
                    if cancel_db.load(std::sync::atomic::Ordering::Acquire)
                        || !core_chk.check_session_guard(&guard_chk)
                    {
                        break;
                    }
                    let t_save = Instant::now();
                    let n = db.save_sync_partition_batch_cancellable(
                        &thread,
                        &rows,
                        conv_upd.as_ref(),
                        Some(cancel_db.as_ref()),
                    );
                    if cancel_db.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    let pkey = normalize_partition(&part_id);
                    wm_batch.push((
                        pkey,
                        thread,
                        min_ts.unwrap_or(0),
                        max_ts.unwrap_or(0),
                        false,
                    ));
                    let save_ms = t_save.elapsed().as_millis();
                    out.push((part_id, msg_len, min_ts, n, save_ms));
                }
                if !wm_batch.is_empty()
                    && !cancel_db.load(std::sync::atomic::Ordering::Acquire)
                    && core_chk.check_session_guard(&guard_chk)
                {
                    db.upsert_sync_watermarks_batch(&wm_batch);
                }
                out
            })
            .await
            .map_err(|e| e.to_string())?;

            if mgr.is_cancelled() || !core.check_session_guard(&guard) {
                return Ok(());
            }

            let mut stats_updates = Vec::with_capacity(results.len());
            for (part_id, msg_len, min_ts, n, save_ms) in results {
                saved += n;
                let key = normalize_partition(&part_id);
                stats_updates.push((key, msg_len as u64, min_ts));
                slog(
                    core,
                    format!("PART partition={part_id} msgs={msg_len} saved={n} save_ms={save_ms}"),
                );
            }
            if let Ok(mut st) = mgr.lock() {
                for (key, cnt, min_ts) in stats_updates {
                    if let Some(first) = min_ts {
                        let cur = st.oldest.get(&key).copied().unwrap_or(i64::MAX);
                        st.oldest.insert(key.clone(), cur.min(first));
                    }
                    if let Some(sess) = st.sessions.get_mut(&batch.sync_id) {
                        let c = sess.counts.entry(key).or_insert(0);
                        *c += cnt;
                    } else {
                        let c = st.counts.entry(key).or_insert(0);
                        *c += cnt;
                    }
                }
            }
        }
    }
    // Registry hội thoại: lưu mọi conversation nhận ở phase conversation —
    // gồm cả thread ẩn/người lạ/OA/Cloud `My Documents` mà `get-last-msgs` không trả.
    if let Some(mut gmap) = conv_gmap.filter(|_| is_conv_phase && !new_convs.is_empty()) {
        // Giải mã ngay các `globalId` 32 ký tự chưa có trong `gmap` trong phase conversation:
        // - Tách riêng `group/` (nhóm) và `oneone/`/`oa/`/`page/` (cá nhân/OA/Cloud).
        // - Nhóm giải mã qua `decrypt_global_ids` + `group_infos_bulk` (`getmg-v2`),
        //   TUYỆT ĐỐI KHÔNG đưa ID nhóm qua `user_profiles_bulk` để không ghi đè tên nhóm thành tên user lạ.
        let mut unknown_user_gids: Vec<String> = Vec::new();
        let mut unknown_group_gids: Vec<String> = Vec::new();
        for c in &new_convs {
            let raw = c.conv_id.trim();
            let is_group_conv = raw.starts_with("group/") || c.conv_type == 2;
            let gid = normalize_partition(raw);
            if !crate::chat::looks_like_global_id(&gid) || gid == me_global || gmap.contains_key(&gid)
            {
                continue;
            }
            if is_group_conv {
                if !unknown_group_gids.iter().any(|x| x == &gid) {
                    unknown_group_gids.push(gid);
                }
            } else if !unknown_user_gids.iter().any(|x| x == &gid) {
                unknown_user_gids.push(gid);
            }
        }
        if !unknown_group_gids.is_empty() {
            let dec = core.decrypt_global_ids(&unknown_group_gids).await;
            if !core.check_session_guard(&guard) {
                return Ok(());
            }
            if !dec.is_empty() {
                let grids: Vec<String> = dec.values().cloned().collect();
                core.db.merge_group_ids(&grids);
                let infos = core.group_infos_bulk(&grids).await;
                if !core.check_session_guard(&guard) {
                    return Ok(());
                }
                let info_map: HashMap<String, String> = infos
                    .into_iter()
                    .filter_map(|g| {
                        let id = g.get("id").and_then(Value::as_str)?.to_string();
                        let nm = g
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        Some((id, nm))
                    })
                    .collect();
                let mut added_pairs = Vec::new();
                for (gid, grid) in dec {
                    let name = info_map.get(&grid).cloned().unwrap_or_default();
                    added_pairs.push((gid.clone(), grid.clone(), name.clone()));
                    gmap.insert(
                        gid,
                        Friend {
                            uid: grid,
                            name,
                            is_friend: false,
                        },
                    );
                }
                if let Ok(mut st) = mgr.lock() {
                    for (gid, grid, name) in &added_pairs {
                        st.gmap.insert(
                            gid.clone(),
                            Friend {
                                uid: grid.clone(),
                                name: name.clone(),
                                is_friend: false,
                            },
                        );
                    }
                }
                core.db.migrate_global_ids(&added_pairs, &me_global);
            }
        }
        if !unknown_user_gids.is_empty() {
            let dec = core.decrypt_global_ids(&unknown_user_gids).await;
            if !core.check_session_guard(&guard) {
                return Ok(());
            }
            if !dec.is_empty() {
                let uids: Vec<String> = dec
                    .values()
                    .filter(|u| !core.is_group(u))
                    .cloned()
                    .collect();
                let profs = core.user_profiles_bulk(&uids).await;
                if !core.check_session_guard(&guard) {
                    return Ok(());
                }
                let mut added_pairs = Vec::new();
                for (gid, uid) in dec {
                    let name = profs
                        .get(&uid)
                        .and_then(|p| p.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let is_oa = profs
                        .get(&uid)
                        .and_then(|p| p.get("oa"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if is_oa && !core.is_group(&uid) {
                        let avatar = profs
                            .get(&uid)
                            .and_then(|p| p.get("avatar"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        core.db.remember_conversation(&uid, &name, avatar, "oa");
                    }
                    added_pairs.push((gid.clone(), uid.clone(), name.clone()));
                    gmap.insert(
                        gid,
                        Friend {
                            uid,
                            name,
                            is_friend: false,
                        },
                    );
                }
                if let Ok(mut st) = mgr.lock() {
                    for (gid, uid, name) in &added_pairs {
                        st.gmap.insert(
                            gid.clone(),
                            Friend {
                                uid: uid.clone(),
                                name: name.clone(),
                                is_friend: false,
                            },
                        );
                    }
                }
                core.db.migrate_global_ids(&added_pairs, &me_global);
            }
        }
        if !core.check_session_guard(&guard) {
            return Ok(());
        }
        let mut user_pairs: Vec<(String, String)> = Vec::with_capacity(new_convs.len());
        let mut group_ids: Vec<String> = Vec::new();
        for c in &new_convs {
            let (id, ctype, name) =
                resolve_conversation(&c.conv_id, c.conv_type, &gmap, &me_global, &me_uid);
            if id.is_empty() || id == "0" {
                continue;
            }
            if !name.is_empty() {
                user_pairs.push((id.clone(), name));
            }
            // Nhóm từ sync-v2 (`conv_type=2`): chỉ đưa id nhóm thật (không phải
            // globalId 32 ký tự viết hoa chưa map) vào registry id nhóm để tránh
            // tạo nhóm ma rỗng bên cạnh nhóm grid số thật từ getlg/v3.
            // Không ghi dòng trống `last_text=""` vào bảng `conversations` ở phase
            // conversation — hội thoại chỉ được materialize khi tin nhắn thật về
            // trong `save_partition`.
            if ctype == "group" && !crate::chat::looks_like_global_id(&id) {
                group_ids.push(id);
            }
        }
        if !user_pairs.is_empty() || !group_ids.is_empty() {
            let db = core.db.clone();
            let core_chk = core.clone();
            let guard_chk = guard.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if !core_chk.check_session_guard(&guard_chk) {
                    return;
                }
                if !user_pairs.is_empty() {
                    db.remember_users_batch(&user_pairs);
                }
                if !group_ids.is_empty() {
                    db.merge_group_ids(&group_ids);
                }
            })
            .await;
        }
    }
    {
        let mut st = mgr.lock()?;
        for c in new_convs {
            if !st.convs.iter().any(|x| x.conv_id == c.conv_id) {
                st.convs.push(c);
            }
        }
        st.batches += 1;
        st.messages += saved;
        touch(&mut st);
        emit_throttled(core, &mut st);
    }

    Ok(())
}

fn normalize_partition(partition: &str) -> String {
    partition
        .trim()
        .strip_prefix("oneone/")
        .or_else(|| partition.trim().strip_prefix("group/"))
        .or_else(|| partition.trim().strip_prefix("oa/"))
        .or_else(|| partition.trim().strip_prefix("page/"))
        .unwrap_or(partition.trim())
        .to_string()
}

/// `conv_type` trong protobuf sync: 1 = 1-1, 2 = nhóm (được loại khỏi query
/// message một-one trong `build_queries`), 3 = OA. Giá trị khác → chưa rõ.
fn conv_type_name(t: u64) -> &'static str {
    match t {
        1 => "user",
        2 => "group",
        3 => "oa",
        _ => "unknown",
    }
}

/// Map một `Conversation` từ sync về hội thoại local:
/// (id uid/số nếu `gmap` phân giải được, loại hội thoại, tên đã biết).
/// Ưu tiên: prefix `group/` → nhóm; globalId của mình → Cloud của tôi;
/// `gmap` (bạn bè + chính mình đã nạp lúc start) → uid số + tên.
fn resolve_conversation(
    conv_id: &str,
    conv_type: u64,
    gmap: &HashMap<String, Friend>,
    me_global: &str,
    me_uid: &str,
) -> (String, &'static str, String) {
    let raw = conv_id.trim();
    if let Some(gid) = raw.strip_prefix("group/") {
        if let Some(f) = gmap.get(gid) {
            if !f.uid.is_empty() {
                return (f.uid.clone(), "group", f.name.clone());
            }
        }
        return (gid.to_string(), "group", String::new());
    }
    let is_oa_prefix = raw.starts_with("oa/") || raw.starts_with("page/");
    let gid = raw
        .strip_prefix("oneone/")
        .or_else(|| raw.strip_prefix("oa/"))
        .or_else(|| raw.strip_prefix("page/"))
        .unwrap_or(raw)
        .to_string();
    if gid.is_empty() || gid == "0" {
        return (gid, "unknown", String::new());
    }
    if !me_global.is_empty() && gid == me_global {
        let id = if me_uid.is_empty() { gid } else { me_uid.to_string() };
        return (id, "cloud", String::new());
    }
    if let Some(f) = gmap.get(&gid) {
        if !f.uid.is_empty() {
            let t = if conv_type == 3 || is_oa_prefix { "oa" } else { "user" };
            return (f.uid.clone(), t, f.name.clone());
        }
    }
    // Không phân giải được globalId → giữ id gốc, suy loại theo prefix/protobuf.
    let fallback_t = if is_oa_prefix {
        "oa"
    } else {
        conv_type_name(conv_type)
    };
    (gid, fallback_t, String::new())
}

/// Khoảng chồng lấp an toàn (60 giây) khi đồng bộ diff để không bỏ sót tin nhắn sát mốc `synced_max_ts`.
const DIFF_OVERLAP_MS: i64 = 60_000;

/// Dựng query đồng bộ theo đợt có ưu tiên: sắp xếp hội thoại chưa xong theo
/// `last_ts` giảm dần (mới nhất trước, tie-break theo `conv_id` cho ổn định)
/// rồi lấy tối đa `max_convs` hội thoại cho đợt hiện tại.
#[allow(dead_code)]
fn build_queries(
    convs: &[Conversation],
    oldest: &HashMap<String, i64>,
    finished: &HashSet<String>,
    max_convs: usize,
) -> Vec<core_sync::SyncQuery> {
    let empty_wm = HashMap::new();
    build_queries_with_watermarks(convs, oldest, finished, &empty_wm, max_convs).0
}

/// Bản hỗ trợ đồng bộ tăng dần (diff sync) dựa trên `sync_watermarks`:
/// - Hội thoại đã `full_synced` và `last_ts <= synced_max_ts` → bỏ qua hoàn toàn (trả vào `skipped`).
/// - Hội thoại đã `full_synced` và có tin mới hơn → chỉ yêu cầu khoảng `[synced_max_ts - 60s .. last_ts]`.
/// - Hội thoại chưa `full_synced` → kéo đầy đủ lịch sử từ mốc `from = 0`.
fn build_queries_with_watermarks(
    convs: &[Conversation],
    oldest: &HashMap<String, i64>,
    finished: &HashSet<String>,
    watermarks: &HashMap<String, (i64, i64, bool)>,
    max_convs: usize,
) -> (Vec<core_sync::SyncQuery>, Vec<String>, usize) {
    let mut skipped_keys = Vec::new();
    let mut delta_count = 0usize;
    let mut candidates: Vec<(u64, &str, core_sync::SyncQuery)> = convs
        .iter()
        .filter_map(|c| {
            let key = normalize_partition(&c.conv_id);
            if key.is_empty() || key == "0" || finished.contains(&key) {
                return None;
            }
            let to = match oldest.get(&key) {
                Some(v) => v - 1,
                None => c.last_ts as i64,
            };
            if to <= 0 {
                return None;
            }
            let from = if let Some(&(_wm_min, wm_max, wm_full)) = watermarks.get(&key) {
                if wm_full && wm_max > 0 {
                    if to <= wm_max {
                        skipped_keys.push(key);
                        return None;
                    }
                    delta_count += 1;
                    (wm_max - DIFF_OVERLAP_MS).max(0)
                } else {
                    0
                }
            } else {
                0
            };
            let raw = c.conv_id.trim();
            let partition = if raw.starts_with("oneone/")
                || raw.starts_with("group/")
                || raw.starts_with("oa/")
                || raw.starts_with("page/")
            {
                raw.to_string()
            } else if c.conv_type == 2 {
                format!("group/{raw}")
            } else {
                format!("oneone/{raw}")
            };
            Some((
                c.last_ts,
                c.conv_id.as_str(),
                core_sync::SyncQuery {
                    partition,
                    from,
                    to,
                    limit: PAGE_LIMIT,
                },
            ))
        })
        .collect();
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    candidates.truncate(max_convs);
    (
        candidates.into_iter().map(|(_, _, q)| q).collect(),
        skipped_keys,
        delta_count,
    )
}

/// Đánh dấu hoàn tất CHỈ cho các hội thoại thuộc `round_to` của đợt hiện tại.
fn mark_round_finished(
    round_to: &HashMap<String, i64>,
    counts: &HashMap<String, u64>,
    oldest: &HashMap<String, i64>,
    finished: &mut HashSet<String>,
) {
    for (key, prev) in round_to {
        let got = counts.get(key).copied().unwrap_or(0);
        let cur = oldest.get(key).copied().unwrap_or(*prev);
        if SINGLE_PASS_RECENT
            || PAGE_LIMIT >= i32::MAX as i64
            || got == 0
            || got < PAGE_LIMIT as u64
            || cur >= *prev
        {
            finished.insert(key.clone());
        }
    }
}

/// Giữ tối đa `max_convs` hội thoại hoạt động gần nhất (`last_ts > 0`) ở chế độ thường;
/// khi `full_mode == true` (`start_full`), giữ toàn bộ hội thoại hợp lệ không cắt 250.
fn cap_recent_conversations(convs: &mut Vec<Conversation>, max_convs: usize, full_mode: bool) {
    convs.retain(|c| {
        let key = normalize_partition(&c.conv_id);
        c.last_ts > 0 && !key.is_empty() && key != "0"
    });
    convs.sort_by(|a, b| b.last_ts.cmp(&a.last_ts).then_with(|| a.conv_id.cmp(&b.conv_id)));
    if !full_mode {
        convs.truncate(max_convs);
    }
}

/// Dựng JSON body cho `CMD_SYNC_REQUEST` (phase `"message"`) đồng thời ép chặt ngân sách
/// byte `<= max_bytes` (3.600 B < ngưỡng ngắt ~4 KB của WS Zalo) bằng cách cắt bớt phần đuôi
/// `queries` nếu `tempKey`/`deviceName` dài, nhưng luôn giữ ít nhất 1 query.
#[allow(clippy::too_many_arguments)]
fn build_capped_message_request(
    sync_id: &str,
    ek_pub: &[u8],
    ik_pub: &[u8],
    device: &str,
    priority: i32,
    mut queries: Vec<core_sync::SyncQuery>,
    ussidx: i64,
    req_id: &str,
    sync_type: i32,
    temp_key: &str,
    max_bytes: usize,
) -> (Vec<core_sync::SyncQuery>, String) {
    loop {
        let body = core_sync::request_body_full(
            sync_id,
            ek_pub,
            ik_pub,
            device,
            "message",
            priority,
            &queries,
            ussidx,
            req_id,
            sync_type,
            temp_key,
        );
        let body_str = body.to_string();
        if body_str.len() <= max_bytes || queries.len() <= 1 {
            return (queries, body_str);
        }
        queries.pop();
    }
}

/// Khởi động pha `"message"` theo mô hình đường ống đa phiên (Multi-Session Prepare Pipeline):
/// chia sẵn toàn bộ hội thoại thành các đợt `< 30` query và gửi ngay cửa sổ đầu tiên
/// (`MAX_OPEN_MESSAGE_SIDS` = 4 phiên song song) để điện thoại chuẩn bị một lượt,
/// không bị khoảng trống hàng đợi gây chớp tắt hay đứng giữa chừng.
async fn start_message_pipeline(core: &Arc<AppCore>, mgr: &Arc<SyncManager>) -> Result<(), String> {
    let guard = core.session_guard();
    let (chunks, skipped_cnt, delta_cnt, full_cnt, total_convs) = {
        let mut st = mgr.lock()?;
        let cap = if SINGLE_MESSAGE_ROUND {
            FIRST_CHUNK_CONVS
        } else if st.full_mode {
            usize::MAX
        } else {
            MAX_SYNC_CONVS
        };
        let (all, skipped_keys, delta_cnt) = build_queries_with_watermarks(
            &st.convs,
            &st.oldest,
            &st.finished,
            &st.watermarks,
            cap,
        );
        let skipped_cnt = skipped_keys.len();
        for k in skipped_keys {
            st.finished.insert(k);
        }
        let full_cnt = all.len().saturating_sub(delta_cnt);
        let step = FIRST_CHUNK_CONVS.max(1);
        let chunks: Vec<Vec<core_sync::SyncQuery>> =
            all.chunks(step).map(|c| c.to_vec()).collect();
        let total_convs = st.convs.len();
        st.phase = "message".into();
        st.sessions.clear();
        st.session_order.clear();
        st.pending_chunks = VecDeque::from(chunks.clone());
        st.total_chunks = chunks.len() as u32;
        st.done_chunks = 0;
        st.chunk_index = 0;
        st.status_code = 5;
        (chunks, skipped_cnt, delta_cnt, full_cnt, total_convs)
    };
    slog(
        core,
        format!(
            "DIFF PLAN total={total_convs} skipped_up_to_date={skipped_cnt} delta={delta_cnt} full={full_cnt} chunks={}",
            chunks.len()
        ),
    );
    if chunks.is_empty() {
        if let Ok(mut st) = mgr.lock() {
            st.running = false;
            st.done = true;
            st.phase.clear();
            st.status = if skipped_cnt > 0 {
                format!("Dữ liệu đã mới nhất ({skipped_cnt}/{total_convs} hội thoại đã đủ)")
            } else {
                format!("Đồng bộ xong: {} tin nhắn", st.messages)
            };
            st.clear_runtime_buffers();
            emit(core, &st);
        }
        if let Ok(mut q) = mgr.queue.lock() {
            *q = None;
        }
        if core.check_session_guard(&guard) {
            core.db.set_setting("initial_sync_done", "1");
            core.db.run_pragma_optimize();
            core.db.shrink_memory();
        }
        slog(core, "ALL DONE (no queries / up-to-date)");
        return Ok(());
    }
    // Tạm hoãn trigger FTS5 sống trong lúc đồng bộ hàng loạt nhiều tin để giữ tốc độ ghi ~50–100ms/2000 tin;
    // sau khi sync xong/huỷ sẽ chạy ANALYZE + backfill FTS5 nhẹ ở nền.
    if full_cnt > 0 || chunks.len() > 1 {
        let db_pause = core.db.clone();
        let _ = tokio::task::spawn_blocking(move || db_pause.pause_fts5_for_bulk_sync()).await;
    }
    dispatch_pending_message_chunks(core, mgr).await
}

/// Bơm thêm các gói tin nhắn đang chờ trong `pending_chunks` cho đủ cửa sổ
/// `MAX_OPEN_MESSAGE_SIDS` phiên đang mở trên server Zalo.
async fn dispatch_pending_message_chunks(
    core: &Arc<AppCore>,
    mgr: &Arc<SyncManager>,
) -> Result<(), String> {
    let mut dispatched = 0usize;
    loop {
        let next_item = {
            let mut st = mgr.lock()?;
            if !st.running || st.phase != "message" {
                None
            } else {
                let open_unreleased = st
                    .sessions
                    .values()
                    .filter(|s| !s.released)
                    .count();
                if open_unreleased >= MAX_OPEN_MESSAGE_SIDS {
                    None
                } else if let Some(queries) = st.pending_chunks.pop_front() {
                    let ik = st.ik.clone().ok_or("thiếu ik")?;
                    let chunk_idx = st.chunk_index;
                    st.chunk_index += 1;
                    st.page += 1;
                    st.ussidx += 1;
                    let tk = if chunk_idx == 0 {
                        st.temp_key.clone()
                    } else {
                        String::new()
                    };
                    Some((ik, chunk_idx, st.ussidx - 1, tk, queries))
                } else {
                    None
                }
            }
        };
        let Some((ik, chunk_idx, ussidx, req_temp_key, raw_queries)) = next_item else {
            break;
        };
        let ek = tokio::task::spawn_blocking(new_keypair)
            .await
            .map_err(|e| e.to_string())??;
        let sync_id = core_sync::random_sync_id();
        let req_id = format!("req_sync_msg_{chunk_idx}");
        let orig_len = raw_queries.len();
        let (queries, body_str) = build_capped_message_request(
            &sync_id,
            &ek.public_key,
            &ik.public_key,
            &device_name(),
            FIRST_CHUNK_PRIORITY,
            raw_queries.clone(),
            ussidx,
            &req_id,
            0,
            &req_temp_key,
            MAX_SYNC_REQ_BYTES,
        );
        // Nếu giới hạn 3.600 B cắt bớt phần đuôi, đẩy phần bị cắt về đầu hàng đợi để không sót hội thoại nào.
        let overflow: Vec<core_sync::SyncQuery> = if queries.len() < orig_len {
            raw_queries[queries.len()..].to_vec()
        } else {
            Vec::new()
        };
        let mut round_to = HashMap::with_capacity(queries.len());
        for q in &queries {
            round_to.insert(normalize_partition(&q.partition), q.to);
        }
        {
            let mut st = mgr.lock()?;
            if !st.running {
                return Ok(());
            }
            if !overflow.is_empty() {
                st.pending_chunks.push_front(overflow);
                st.total_chunks += 1;
            }
            st.sync_id = sync_id.clone();
            st.sessions.insert(
                sync_id.clone(),
                MsgSession {
                    chunk_idx,
                    ek,
                    record: None,
                    queries: queries.clone(),
                    round_to,
                    counts: HashMap::new(),
                    round_last: None,
                    round_seen: HashSet::new(),
                    queued_batches: 0,
                    received_last: false,
                    done: false,
                    released: false,
                    reprepared: false,
                    status_code: 5,
                    last_activity: Instant::now(),
                },
            );
            st.session_order.push(sync_id.clone());
            st.status = if st.done_chunks == 0 {
                format!(
                    "Đang đồng bộ liên tục {} hội thoại (đã gửi {} gói)…",
                    st.convs.len(),
                    st.session_order.len()
                )
            } else {
                format!(
                    "Đang đồng bộ ({}/{} hội thoại · {} tin nhắn)…",
                    st.finished.len(),
                    st.convs.len(),
                    st.messages
                )
            };
            touch(&mut st);
            emit(core, &st);
        }
        {
            let core_p = core.clone();
            let sid_p = sync_id.clone();
            let _ = tokio::task::spawn_blocking(move || persist_active_sync_id(&core_p, &sid_p))
                .await;
        }
        slog(
            core,
            format!(
                "CHUNK {chunk_idx} PREPARE convs={} bytes={} prio={FIRST_CHUNK_PRIORITY} ussidx={ussidx} sid={sync_id}",
                queries.len(),
                body_str.len()
            ),
        );
        ws_send_sync_rpc(core, mgr, &req_id, core_sync::CMD_SYNC_REQUEST, 0, &body_str).await?;
        dispatched += 1;
        // Giãn nhẹ 60ms giữa các gói chuẩn bị ban đầu sau khi nhận ACK để tránh dồn khung trên WS.
        if dispatched < MAX_OPEN_MESSAGE_SIDS {
            let has_more = mgr
                .lock()
                .map(|s| !s.pending_chunks.is_empty())
                .unwrap_or(false);
            if has_more {
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
        }
    }
    Ok(())
}

/// Phát hiện và giải cứu các phiên tin nhắn bị đứng im (kể cả 0 batch lẫn nhận dở 1 phần rồi
/// mất batch cuối gây treo ở ~31%):
/// - Nếu còn lượt retry (`reprepare_attempts < 4`): giải phóng `sid` cũ và xếp lại đúng các
///   hội thoại chưa xong vào `pending_chunks`.
/// - Nếu đã hết lượt retry mà vẫn kẹt: bỏ qua phần kẹt (không đánh dấu `full_synced` trong DB)
///   để mở khe chạy tiếp các chunk sau hoặc chốt hoàn tất các tin đã nhận.
async fn reprepare_stalled_sessions(core: &Arc<AppCore>, mgr: &Arc<SyncManager>) -> bool {
    type StalledSessionItem = (String, u32, usize, Vec<core_sync::SyncQuery>, bool);
    let (stalled, should_finish_all): (Vec<StalledSessionItem>, bool) = {
        let Ok(mut st) = mgr.lock() else {
            return false;
        };
        if !st.running || st.phase != "message" {
            return false;
        }
        let finished = st.finished.clone();
        let order = st.session_order.clone();
        let mut out = Vec::new();
        for sid in &order {
            // Mỗi chunk tự có cờ `sess.reprepared` (tối đa 1 lần retry/chunk); giữ trần toàn cục rộng
            // (24 lần) để 1 vài chunk chậm không bao giờ đốt hết lượt khiến các chunk sau bị bỏ rơi.
            let can_retry_more = st.reprepare_attempts < 24;
            if let Some(sess) = st.sessions.get_mut(sid) {
                if sess.done || sess.queued_batches > 0 || sess.received_last {
                    continue;
                }
                let stall_secs = if sess.status_code == 4 { 90 } else { 45 };
                if sess.last_activity.elapsed() < Duration::from_secs(stall_secs) {
                    continue;
                }
                let seen_cnt = sess.round_seen.len();
                let chunk_idx = sess.chunk_idx;
                let do_retry = !sess.reprepared && can_retry_more;
                sess.reprepared = true;
                sess.done = true;
                sess.released = true;

                let remaining: Vec<core_sync::SyncQuery> = if do_retry {
                    sess.queries
                        .iter()
                        .filter(|q| {
                            let key = normalize_partition(&q.partition);
                            !finished.contains(&key)
                                && sess.counts.get(&key).copied().unwrap_or(0) == 0
                        })
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
                out.push((sid.clone(), chunk_idx, seen_cnt, remaining, do_retry));
                if do_retry {
                    st.reprepare_attempts += 1;
                }
            }
        }
        if out.is_empty() {
            return false;
        }
        for (sid, _, _, qs, do_retry) in &out {
            if let Some(sess) = st.sessions.get(sid) {
                let round_to = sess.round_to.clone();
                let counts = sess.counts.clone();
                let oldest = st.oldest.clone();
                // Ghi nhận các partition đã nhận được dữ liệu để thanh tiến trình tăng trung thực.
                for k in round_to.keys() {
                    if counts.get(k).copied().unwrap_or(0) > 0 || oldest.contains_key(k) {
                        st.finished.insert(k.clone());
                    }
                }
            }
            if *do_retry && !qs.is_empty() {
                st.pending_chunks.push_back(qs.clone());
            } else {
                st.done_chunks += 1;
            }
        }
        touch(&mut st);
        let all_done_now = st.pending_chunks.is_empty() && st.sessions.values().all(|s| s.done);
        emit(core, &st);
        (out, all_done_now)
    };

    for (sid, cidx, seen_cnt, qs, do_retry) in stalled {
        slog(
            core,
            format!(
                "RECOVER stalled CHUNK {cidx} sid={sid} (seen={seen_cnt} batches, retry={do_retry}) -> requeue {} convs",
                qs.len()
            ),
        );
        let rel = core_sync::release_body_with_reason(
            &sid,
            core_sync::RELEASE_OUTDATED,
            "req_sync_reprepare_rel",
        );
        let _ = ws_send_with_reconnect(core, mgr, core_sync::CMD_SYNC_RELEASE, 0, &rel.to_string()).await;
    }
    if should_finish_all {
        complete_synced_so_far(core, "stalled_chunks_recovered");
    } else {
        let _ = dispatch_pending_message_chunks(core, mgr).await;
    }
    true
}

/// Một phiên `syncId` trong pipeline tin nhắn đã nhận đủ toàn bộ batch:
/// - Đánh dấu hoàn tất các hội thoại thuộc phiên đó.
/// - Nếu còn gói chờ trong `pending_chunks`: retire phiên vừa xong bằng `RELEASE_OUTDATED (3)`
///   để giải phóng khe máy chủ rồi lập tức bơm gói tiếp theo (điện thoại luôn có việc, không chớp tắt).
/// - Khi không còn gói chờ và TẤT CẢ phiên đang chạy đều xong: gửi `RELEASE_SUCCESS (1)` DUY NHẤT 1 lần!
async fn on_message_session_finished(
    core: &Arc<AppCore>,
    mgr: &Arc<SyncManager>,
    sid: &str,
) -> Result<(), String> {
    let guard = core.session_guard();
    let (all_done, has_pending, chunk_idx, finished_len, total_convs, total_msgs, release_all, finished_marks) = {
        let mut st = mgr.lock()?;
        let Some(sess) = st.sessions.get_mut(sid) else {
            return Ok(());
        };
        if sess.done {
            return Ok(());
        }
        sess.done = true;
        let cidx = sess.chunk_idx;
        let round_to = sess.round_to.clone();
        let counts = sess.counts.clone();
        let oldest = st.oldest.clone();
        mark_round_finished(&round_to, &counts, &oldest, &mut st.finished);
        // Chỉ cho phép đánh dấu `mark_full = true` với các partition giải mã sạch 100% không lỗi protobuf/zstd.
        let finished_marks: Vec<(String, i64)> = round_to
            .iter()
            .filter(|(k, _)| {
                st.finished.contains(*k) && !st.decode_failed_partitions.contains(*k)
            })
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        st.done_chunks += 1;
        st.last_chunk_done = Some(cidx);
        let fin = st.finished.len();
        let tot = st.convs.len();
        let msgs = st.messages;
        let has_pending = !st.pending_chunks.is_empty();
        let all_sessions_done = st.sessions.values().all(|s| s.done);
        if !has_pending && all_sessions_done {
            st.running = false;
            st.done = true;
            let sids = collect_unreleased_sids(&mut st);
            st.phase.clear();
            st.status = format!(
                "Đồng bộ hoàn tất: {} tin nhắn ({} hội thoại)",
                st.messages, fin
            );
            st.last_emit = Some(Instant::now());
            st.clear_runtime_buffers();
            emit(core, &st);
            (true, false, cidx, fin, tot, msgs, sids, finished_marks)
        } else {
            // Nếu còn gói chờ: đánh dấu phiên vừa xong sẽ retire bằng RELEASE_OUTDATED để nhường slot ngay.
            if has_pending {
                if let Some(s) = st.sessions.get_mut(sid) {
                    s.released = true;
                }
            }
            st.status = format!(
                "Đã nhận {} tin nhắn ({}/{} hội thoại)…",
                st.messages, fin, tot
            );
            st.last_emit = Some(Instant::now());
            emit(core, &st);
            (false, has_pending, cidx, fin, tot, msgs, Vec::new(), finished_marks)
        }
    };
    if !finished_marks.is_empty() && core.check_session_guard(&guard) {
        let db = core.db.clone();
        let core_chk = core.clone();
        let guard_chk = guard.clone();
        let wm_batch: Vec<(String, String, i64, i64, bool)> = finished_marks
            .into_iter()
            .map(|(k, max_ts)| (k, String::new(), 0, max_ts, true))
            .collect();
        let _ = tokio::task::spawn_blocking(move || {
            if core_chk.check_session_guard(&guard_chk) {
                db.upsert_sync_watermarks_batch(&wm_batch);
            }
        })
        .await;
    }
    slog(
        core,
        format!("CHUNK {chunk_idx} DONE sid={sid} finished={finished_len}/{total_convs} msgs={total_msgs}"),
    );
    if all_done {
        release_sids_list(core, release_all, core_sync::RELEASE_SUCCESS, "req_sync_msg_done");
        slog(core, "ALL DONE");
        if let Ok(mut q) = mgr.queue.lock() {
            *q = None;
        }
        if !core.check_session_guard(&guard) {
            return Ok(());
        }
        let core_res = core.clone();
        tokio::spawn(async move {
            if !core_res.check_session_guard(&guard) {
                return;
            }
            let db_rep = core_res.db.clone();
            let core_chk = core_res.clone();
            let guard_chk = guard.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if core_chk.check_session_guard(&guard_chk) {
                    db_rep.set_setting("initial_sync_done", "1");
                    let rx_fixed = db_rep.backfill_reactions_from_ledger();
                    if rx_fixed > 0 {
                        slog(
                            &core_chk,
                            format!("BACKFILLED reactions from ledger onto {rx_fixed} messages"),
                        );
                    }
                    db_rep.resume_fts5_after_bulk_sync();
                    db_rep.shrink_memory();
                }
            })
            .await;
            if !core_res.check_session_guard(&guard) {
                return;
            }
            let _ = core_res.request_old_reactions_with_cooldown(false, std::time::Duration::ZERO);
            let _ = core_res.request_old_reactions_with_cooldown(true, std::time::Duration::ZERO);
            let n = core_res.resolve_unknown_senders(None, 1000).await;
            if n > 0 {
                slog(&core_res, format!("RESOLVED {n} unknown group member names"));
            }
            if core_res.check_session_guard(&guard) {
                core_res.emit("sync-postprocess-done", json!({}));
            }
        });
        return Ok(());
    }
    if has_pending {
        let rel = core_sync::release_body_with_reason(
            sid,
            core_sync::RELEASE_OUTDATED,
            "req_sync_msg_outdated",
        );
        slog(core, format!("RETIRE completed sid={sid} (OutDated) -> pump next"));
        let _ = ws_send_with_reconnect(core, mgr, core_sync::CMD_SYNC_RELEASE, 0, &rel.to_string()).await;
        dispatch_pending_message_chunks(core, mgr).await?;
    }
    Ok(())
}

/// Nâng loại tin nhắn khi protobuf trả `webchat` nhưng payload JSON thực chất là thẻ `chat.ecard`
/// (nhắc hẹn `action.open.reminder`, thiệp chào mừng `action.open.sendsticker` / `ecard_`),
/// video hoặc tệp đính kèm.
fn refine_sync_msg_type(base_type: String, content_json: &str) -> String {
    if base_type == "webchat" {
        if content_json.contains("action.open.reminder")
            || content_json.contains("action.open.sendsticker")
            || (content_json.contains("show.profile") && content_json.contains("ecard_"))
        {
            return "chat.ecard".to_string();
        }
        let low = content_json.to_ascii_lowercase();
        if low.contains("\"atttype\":\"chat.video")
            || low.contains("\"atttype\":\"video\"")
            || low.contains("\"action\":\"chat.video")
            || ((low.contains("\"href\":\"http") || low.contains("\"fileurl\":\"http"))
                && (low.contains(".mp4\"") || low.contains(".mov\"") || low.contains(".mp4?")))
        {
            return "chat.video.msg".to_string();
        }
        if low.contains("\"atttype\":\"share.file\"") || low.contains("\"action\":\"share.file\"") {
            return "share.file".to_string();
        }
    }
    base_type
}

/// Chuẩn hoá một partition thành danh sách bản ghi phẳng + metadata hội thoại để lưu 1 transaction.
/// KHÔNG tự tải hàng chục nghìn ảnh/file lịch sử cũ trong lúc đồng bộ (ảnh/file tải on-demand mượt
/// khi mở hội thoại, tránh treo CPU/RAM/mạng).
fn prepare_partition_batch(
    part: &proto::Partition,
    gmap: &HashMap<String, Friend>,
    me_global: &str,
    me_uid: &str,
) -> Option<(String, Vec<crate::db::SyncMsgRow>, Option<crate::db::SyncConvUpdate>)> {
    if part.messages.is_empty() {
        return None;
    }
    let global_key = normalize_partition(&part.id);
    if global_key.is_empty() || global_key == "0" {
        return None;
    }
    let thread = gmap
        .get(&global_key)
        .map(|f| f.uid.clone())
        .unwrap_or_else(|| global_key.clone());
    if thread.is_empty() || thread == "0" {
        return None;
    }
    let mut rows = Vec::with_capacity(part.messages.len());
    let mut deleted_in_part: HashSet<String> = HashSet::new();
    let mut recalled_in_part: HashSet<String> = HashSet::new();
    for m in &part.messages {
        let base_type = msg_type_name(m.msg_type);
        let (mut content_json, mut text) = message_content(m, &base_type, gmap);
        let msg_type = refine_sync_msg_type(base_type, &content_json);
        let mut recall_ids = Vec::new();
        let mut delete_ids = Vec::new();
        if msg_type == "chat.delete" {
            delete_ids = crate::chat::deleted_ids_from_content(&content_json);
            if delete_ids.is_empty() && !m.content.trim().is_empty() {
                delete_ids = crate::chat::deleted_ids_from_content(&m.content);
            }
            if delete_ids.is_empty() {
                continue;
            }
            for id in &delete_ids {
                deleted_in_part.insert(id.clone());
            }
            text.clear();
            content_json.clear();
        } else if msg_type == "chat.undo" {
            recall_ids = crate::chat::recalled_ids_from_content(&content_json);
            if recall_ids.is_empty() && !m.content.trim().is_empty() {
                recall_ids = crate::chat::recalled_ids_from_content(&m.content);
            }
            for id in &recall_ids {
                recalled_in_part.insert(id.clone());
            }
            text = "Tin nhắn đã được thu hồi".to_string();
            content_json = r#"{"recalled":true}"#.to_string();
        } else if text.is_empty() && content_json.is_empty() {
            continue;
        }
        let mine = m.sender_id == "0"
            || (!me_uid.is_empty() && m.sender_id == me_uid)
            || (!me_global.is_empty() && m.sender_id == me_global);
        let sender_uid = if mine {
            me_uid.to_string()
        } else {
            gmap.get(&m.sender_id)
                .map(|f| f.uid.as_str())
                .filter(|u| !u.is_empty())
                .unwrap_or(m.sender_id.as_str())
                .to_string()
        };
        let sender = if mine {
            String::new()
        } else {
            gmap.get(&m.sender_id)
                .map(|f| f.name.clone())
                .unwrap_or_else(|| m.sender_id.clone())
        };
        let cid_opt = if m.client_id > 0 {
            Some(m.client_id.to_string())
        } else {
            None
        };
        let mid_opt = if m.global_id.is_empty() || m.global_id == "0" {
            None
        } else {
            Some(m.global_id.clone())
        };
        rows.push(crate::db::SyncMsgRow {
            direction: if mine { "me".to_string() } else { "them".to_string() },
            sender,
            sender_uid,
            text,
            ts: m.timestamp as i64,
            msg_id: mid_opt,
            cli_msg_id: cid_opt,
            msg_type,
            content: content_json,
            recall_ids,
            delete_ids,
        });
    }
    if rows.is_empty() {
        return None;
    }
    let group_partition = part.id.starts_with("group/");
    let oa_partition = part.id.starts_with("oa/") || part.id.starts_with("page/");
    let cloud = (!me_uid.is_empty() && thread == me_uid)
        || (!me_global.is_empty() && global_key == me_global);
    let is_known_friend = gmap
        .get(&global_key)
        .map(|f| f.is_friend)
        .unwrap_or(false);
    let any_oa_msg = oa_partition
        || (!group_partition
            && !cloud
            && !is_known_friend
            && rows
                .iter()
                .any(|r| crate::chat::content_hints_oa(&r.msg_type, &r.content)));
    let ctype = if group_partition {
        "group"
    } else if cloud {
        "cloud"
    } else if any_oa_msg {
        "oa"
    } else {
        "user"
    };
    let name = gmap
        .get(&global_key)
        .map(|f| f.name.clone())
        .unwrap_or_default();
    let is_deleted_target = |m: &proto::SyncMessage| -> bool {
        if deleted_in_part.is_empty() {
            return false;
        }
        (!m.global_id.is_empty() && deleted_in_part.contains(&m.global_id))
            || (m.client_id > 0 && deleted_in_part.contains(&m.client_id.to_string()))
    };
    let last = part
        .messages
        .iter()
        .filter(|m| msg_type_name(m.msg_type) != "chat.delete" && !is_deleted_target(m))
        .max_by_key(|m| m.timestamp);
    let conv_upd = if let Some(m) = last {
        let base_mt = msg_type_name(m.msg_type);
        let (content_json, raw_text) = message_content(m, &base_mt, gmap);
        let mut mt = refine_sync_msg_type(base_mt, &content_json);
        let is_recalled_target = (!m.global_id.is_empty()
            && recalled_in_part.contains(&m.global_id))
            || (m.client_id > 0 && recalled_in_part.contains(&m.client_id.to_string()));
        let text = if mt == "chat.undo" || is_recalled_target {
            mt = "chat.undo".to_string();
            "Tin nhắn đã được thu hồi".to_string()
        } else {
            raw_text
        };
        let hint_oa = any_oa_msg || crate::chat::content_hints_oa(&mt, &content_json);
        let label: String = text.chars().take(120).collect();
        let last_cid = if m.client_id > 0 {
            m.client_id.to_string()
        } else {
            String::new()
        };
        Some(crate::db::SyncConvUpdate {
            conv_type: ctype.to_string(),
            name,
            hint_oa,
            last_label: label,
            last_msg_type: mt,
            last_ts: m.timestamp as i64,
            last_msg_id: m.global_id.clone(),
            last_cli_msg_id: last_cid,
        })
    } else {
        Some(crate::db::SyncConvUpdate {
            conv_type: ctype.to_string(),
            name,
            hint_oa: false,
            last_label: String::new(),
            last_msg_type: String::new(),
            last_ts: 0,
            last_msg_id: String::new(),
            last_cli_msg_id: String::new(),
        })
    };
    Some((thread, rows, conv_upd))
}

#[cfg(test)]
fn save_partition(
    core: &AppCore,
    part: &proto::Partition,
    gmap: &HashMap<String, Friend>,
    me_global: &str,
) -> u64 {
    let me_uid = AppCore::lock(&core.ctx)
        .ok()
        .and_then(|g| g.uid.clone())
        .unwrap_or_default();
    let Some((thread, rows, conv_upd)) = prepare_partition_batch(part, gmap, me_global, &me_uid)
    else {
        return 0;
    };
    core.db
        .save_sync_partition_batch(&thread, &rows, conv_upd.as_ref())
}

/// Chuẩn hoá nội dung sync thành JSON mà UI đã biết render.
fn message_content(
    m: &proto::SyncMessage,
    msg_type: &str,
    gmap: &HashMap<String, Friend>,
) -> (String, String) {
    let raw = m.content.trim();
    let parsed = serde_json::from_str::<Value>(raw).ok();
    let mut obj = match &parsed {
        Some(Value::Object(o)) => o.clone(),
        _ => serde_json::Map::new(),
    };
    if let Some(meta) = &m.meta {
        if let Some(a) = meta.attaches.first() {
            let mut put = |k: &str, v: String| {
                if !v.is_empty() {
                    obj.entry(k.to_string()).or_insert(Value::String(v));
                }
            };
            put("attType", a.att_type.clone());
            put("action", a.action.clone());
            put("params", a.params.clone());
            put("title", a.title.clone());
            put("href", a.href.clone());
            put("thumb", a.thumb.clone());
            put("description", a.description.clone());
            put("extInfo", a.ext_info.clone());
            put("extra", a.extra.clone());
            put("remains", a.remains.clone());
            put("zinstantData", a.zinstant_data.clone());
            put("zinstantMsg", a.zinstant_msg.clone());
            if msg_type == "chat.sticker" {
                if a.cat_id > 0 {
                    obj.entry("catId".to_string())
                        .or_insert(Value::Number(a.cat_id.into()));
                }
                if a.id > 0 {
                    obj.entry("id".to_string())
                        .or_insert(Value::Number(a.id.into()));
                }
            }
        }
        if meta.attaches.len() > 1 {
            let extra: Vec<Value> = meta
                .attaches
                .iter()
                .map(|a| {
                    json!({
                        "attType": a.att_type,
                        "action": a.action,
                        "title": a.title,
                        "href": a.href,
                        "thumb": a.thumb,
                        "description": a.description,
                        "params": a.params,
                        "extInfo": a.ext_info,
                        "extra": a.extra,
                        "remains": a.remains,
                        "zinstantData": a.zinstant_data,
                        "zinstantMsg": a.zinstant_msg,
                    })
                })
                .collect();
            obj.entry("attaches".to_string())
                .or_insert(Value::Array(extra));
        }
        if let Some(prop) = &meta.property {
            // Chỉ giữ `propertyExt` khi thực sự có `mentions` hoặc `decorInfo` (bỏ telemetry mặc định
            // `shouldParseLinkOrContact`/`sSrcType`/`emoji` giúp giảm ~55MB dung lượng DB khi sync).
            if prop.ext.contains("mentions") || prop.ext.contains("decorInfo") {
                let mut pobj = serde_json::Map::new();
                if prop.size != 0 {
                    pobj.insert("size".into(), Value::Number(prop.size.into()));
                }
                if prop.color != 0 {
                    pobj.insert("color".into(), Value::Number(prop.color.into()));
                }
                if prop.prop_type != 0 {
                    pobj.insert("type".into(), Value::Number(prop.prop_type.into()));
                }
                if prop.sub_type != 0 {
                    pobj.insert("subType".into(), Value::Number(prop.sub_type.into()));
                }
                if !prop.ext.is_empty() {
                    pobj.insert("ext".into(), Value::String(prop.ext.clone()));
                }
                if !pobj.is_empty() {
                    obj.entry("propertyExt".to_string())
                        .or_insert(Value::Object(pobj));
                }
            }
        }
        if let Some(q) = &meta.quote {
            if !q.msg.is_empty()
                || !q.attach.is_empty()
                || !q.partial_quote.is_empty()
                || !q.from_d.is_empty()
                || q.ts > 0
                || q.cli_msg_id > 0
            {
                let mut qobj = serde_json::Map::new();
                // Phân giải globalId 32 ký tự trong `q.owner_id` → uid + tên thật.
                let resolved_owner = gmap.get(&q.owner_id);
                let owner_uid = resolved_owner
                    .map(|f| f.uid.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(q.owner_id.as_str());
                if !owner_uid.is_empty() {
                    qobj.insert("ownerId".into(), Value::String(owner_uid.to_string()));
                }
                let from_d = if !q.from_d.is_empty() {
                    q.from_d.clone()
                } else {
                    resolved_owner
                        .map(|f| f.name.clone())
                        .unwrap_or_default()
                };
                if !from_d.is_empty() {
                    qobj.insert("fromD".into(), Value::String(from_d));
                }
                if !q.msg.is_empty() {
                    qobj.insert("msg".into(), Value::String(q.msg.clone()));
                }
                if !q.attach.is_empty() {
                    qobj.insert("attach".into(), Value::String(q.attach.clone()));
                }
                if !q.partial_quote.is_empty() {
                    qobj.insert("partialQuote".into(), Value::String(q.partial_quote.clone()));
                }
                if q.cli_msg_type > 0 {
                    qobj.insert("cliMsgType".into(), Value::Number(q.cli_msg_type.into()));
                }
                if q.ts > 0 {
                    qobj.insert("ts".into(), Value::Number(q.ts.into()));
                }
                if q.cli_msg_id > 0 {
                    qobj.insert("cliMsgId".into(), Value::String(q.cli_msg_id.to_string()));
                }
                if !q.global_msg_id.is_empty() && q.global_msg_id != "0" {
                    qobj.insert("globalMsgId".into(), Value::String(q.global_msg_id.clone()));
                }
                obj.entry("quote".to_string())
                    .or_insert(Value::Object(qobj));
            }
        }
    }
    // Bảo toàn mảng `mentions` (từ content gốc, `property.ext`, hoặc `attaches[].params`/`ext_info`).
    if let Some(mentions) = extract_sync_mentions(m, &obj, gmap) {
        obj.insert("mentions".to_string(), mentions);
    }
    if msg_type == "chat.sticker" {
        if let Some(inner) = raw.strip_prefix("[^").and_then(|s| s.strip_suffix("^]")) {
            let mut it = inner.split(',');
            if let (Some(cat), Some(sid)) = (it.next(), it.next()) {
                if let (Ok(cat), Ok(sid)) = (cat.trim().parse::<i64>(), sid.trim().parse::<i64>()) {
                    obj.entry("catId".to_string())
                        .or_insert(Value::Number(cat.into()));
                    obj.entry("id".to_string())
                        .or_insert(Value::Number(sid.into()));
                }
            }
        }
    }
    if matches!(
        msg_type,
        "chat.gif" | "chat.photo" | "chat.video.msg" | "chat.video.live.msg"
    ) && raw.starts_with("http")
    {
        obj.entry("href".to_string())
            .or_insert(Value::String(raw.to_string()));
        if msg_type == "chat.photo" {
            obj.entry("thumb".to_string())
                .or_insert(Value::String(raw.to_string()));
        }
    }
    if msg_type == "share.file" && obj.get("title").is_none() && !raw.is_empty() {
        obj.entry("title".to_string())
            .or_insert(Value::String(raw.to_string()));
    }
    let content_json = if obj.is_empty() {
        match &parsed {
            Some(Value::Object(_)) => "{}".to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => raw.to_string(),
        }
    } else {
        Value::Object(obj.clone()).to_string()
    };
    let action_low = obj
        .get("action")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_rtf = action_low == "rtf";
    let is_contact_card = action_low == "recommened.user"
        || action_low == "recommend.user"
        || matches!(msg_type, "chat.contact" | "chat.vcard");
    let obj_text = |o: &serde_json::Map<String, Value>| -> Option<String> {
        let non_empty = |k: &str| {
            o.get(k)
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && !crate::chat::looks_like_raw_json(s))
                .map(str::to_string)
        };
        if is_contact_card {
            let cap = o
                .get("description")
                .and_then(|x| x.as_str())
                .filter(|s| crate::chat::looks_like_raw_json(s))
                .and_then(|s| serde_json::from_str::<Value>(s.trim()).ok())
                .and_then(|v| {
                    v.get("caption")
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|c| !c.is_empty() && !crate::chat::looks_like_raw_json(c))
                        .map(str::to_string)
                });
            return cap.or_else(|| non_empty("title").map(|nm| format!("[Danh thiếp] {nm}")));
        }
        if action_low == "zinstant.bankcard" {
            return Some("[Tài khoản ngân hàng]".to_string());
        }
        let raw_title = o.get("title").and_then(|x| x.as_str()).map(str::trim).unwrap_or("");
        if action_low.contains("call")
            || raw_title.eq_ignore_ascii_case("sendBubbleMessage")
            || raw_title.eq_ignore_ascii_case("sendGroupCallMessage")
        {
            return non_empty("description")
                .filter(|d| {
                    !d.eq_ignore_ascii_case("sendBubbleMessage")
                        && !d.eq_ignore_ascii_case("sendGroupCallMessage")
                })
                .or_else(|| Some("[Cuộc gọi]".to_string()));
        }
        if is_rtf {
            non_empty("title").or_else(|| non_empty("description"))
        } else {
            non_empty("description").or_else(|| non_empty("title"))
        }
    };
    let fallback_label = if msg_type == "chat.sticker" {
        String::new()
    } else if msg_type == "chat.recommended" {
        if action_low.contains("link") {
            "[Liên kết]".to_string()
        } else if action_low.contains("bankcard") {
            "[Tài khoản ngân hàng]".to_string()
        } else if action_low.contains("user") || action_low.contains("card") {
            "[Danh thiếp]".to_string()
        } else if action_low.contains("call")
            || obj.get("call_id").is_some()
            || obj.get("callType").is_some()
        {
            "[Cuộc gọi]".to_string()
        } else {
            "[Liên kết]".to_string()
        }
    } else {
        media_label(msg_type).to_string()
    };
    let is_plain_text_kind = msg_type.is_empty() || msg_type == "webchat";
    let text = match &parsed {
        Some(Value::String(s))
            if !s.is_empty() && (is_plain_text_kind || !crate::chat::looks_like_raw_json(s)) =>
        {
            s.clone()
        }
        Some(Value::Object(o)) => obj_text(o).or_else(|| obj_text(&obj)).unwrap_or(fallback_label),
        _ => {
            if is_rtf {
                obj_text(&obj).unwrap_or_else(|| raw.to_string())
            } else if !raw.is_empty()
                && !raw.starts_with("http")
                && msg_type != "chat.sticker"
                && (is_plain_text_kind || !crate::chat::looks_like_raw_json(raw))
            {
                raw.to_string()
            } else {
                fallback_label
            }
        }
    };
    (content_json, text)
}

/// Rút mảng `mentions` (`[{uid, pos, len, type}]`) từ `obj`, `meta.property.ext`, hoặc
/// `meta.attaches[].params`/`ext_info`, đồng thời phân giải `globalId` 32 ký tự trong `uid` sang uid số.
fn extract_sync_mentions(
    m: &proto::SyncMessage,
    obj: &serde_json::Map<String, Value>,
    gmap: &HashMap<String, Friend>,
) -> Option<Value> {
    let pick_from_val = |v: &Value| -> Option<Vec<Value>> {
        match v {
            Value::Array(arr) if !arr.is_empty() => {
                // Chỉ chấp nhận mảng object mang đặc trưng mention (`uid` / `pos` / `len`).
                if arr.iter().any(|it| {
                    it.is_object()
                        && (it.get("uid").is_some()
                            || it.get("pos").is_some()
                            || it.get("len").is_some())
                }) {
                    Some(arr.clone())
                } else {
                    None
                }
            }
            Value::Object(map) => {
                for key in ["mentions", "mentionInfo"] {
                    if let Some(sub) = map.get(key) {
                        match sub {
                            Value::Array(arr) if !arr.is_empty() => return Some(arr.clone()),
                            Value::String(s) => {
                                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(s.trim())
                                {
                                    if !arr.is_empty() {
                                        return Some(arr);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                None
            }
            _ => None,
        }
    };

    let mut raw_arr = obj
        .get("mentions")
        .and_then(|v| match v {
            Value::Array(a) if !a.is_empty() => Some(a.clone()),
            Value::String(s) => serde_json::from_str::<Value>(s.trim())
                .ok()
                .and_then(|p| pick_from_val(&p)),
            _ => None,
        });

    if raw_arr.is_none() {
        if let Some(meta) = &m.meta {
            if !meta.mentions.is_empty() {
                let list: Vec<Value> = meta
                    .mentions
                    .iter()
                    .filter(|item| !item.uid.trim().is_empty() || item.len > 0)
                    .map(|item| {
                        json!({
                            "uid": item.uid,
                            "pos": item.pos,
                            "len": item.len,
                            "type": item.mention_type,
                        })
                    })
                    .collect();
                if !list.is_empty() {
                    raw_arr = Some(list);
                }
            }
            if raw_arr.is_none() {
                if let Some(prop) = &meta.property {
                    let ext = prop.ext.trim();
                    if !ext.is_empty() {
                        if let Ok(v) = serde_json::from_str::<Value>(ext) {
                            raw_arr = pick_from_val(&v);
                        }
                    }
                }
            }
            if raw_arr.is_none() {
                for a in &meta.attaches {
                    for s in [a.params.trim(), a.ext_info.trim()] {
                        if s.is_empty() {
                            continue;
                        }
                        if let Ok(v) = serde_json::from_str::<Value>(s) {
                            if let Some(found) = pick_from_val(&v) {
                                raw_arr = Some(found);
                                break;
                            }
                        }
                    }
                    if raw_arr.is_some() {
                        break;
                    }
                }
            }
        }
    }

    let mut arr = raw_arr?;
    for item in &mut arr {
        if let Some(map) = item.as_object_mut() {
            if let Some(uid_str) = map.get("uid").and_then(Value::as_str) {
                if let Some(friend) = gmap.get(uid_str) {
                    if !friend.uid.is_empty() {
                        map.insert("uid".into(), Value::String(friend.uid.clone()));
                    }
                }
            }
        }
    }
    Some(Value::Array(arr))
}

/// Bảng ánh xạ mã `msgType` dạng số sang định danh chuỗi cho luồng đồng bộ `transfer-sync-v2`.
fn msg_type_name(t: i32) -> String {
    match t {
        0 | 1 | 20 => "webchat",
        2 | 37 => "chat.doodle",
        3 | 4 | 31 | 32 => "chat.photo",
        6 => "chat.voice",
        10 => "chat.sticker",
        12 | 38 => "chat.recommended",
        14 | 16 | 17 | 28 | 51 => "chat.ecard",
        15 => "chat.list.action",
        18 | 43 => "chat.location.new",
        19 | 44 => "chat.video.msg",
        21 | 40 => "chat.link",
        22 | 46 => "share.file",
        23 | 49 => "chat.gif",
        24 | 52 => "chat.webcontent",
        25 => "chat.video.live.msg",
        26 => "group.poll",
        33 => "chat.delete",
        36 | 45 => "chat.undo",
        53 | 61 => "chat.webcontent.v2",
        _ => "webchat",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gmap(entries: &[(&str, &str, &str)]) -> HashMap<String, Friend> {
        entries
            .iter()
            .map(|(gid, uid, name)| {
                (
                    gid.to_string(),
                    Friend {
                        uid: uid.to_string(),
                        name: name.to_string(),
                        is_friend: true,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn resolve_conversation_maps_group_cloud_friend_and_unknown() {
        let gm = gmap(&[("G1", "u1", "An")]);
        // Prefix group/ → id nhóm giữ nguyên (kể cả id toàn chữ số).
        let (id, t, n) = resolve_conversation("group/2000000000000000001", 2, &gm, "MG", "me1");
        assert_eq!((id.as_str(), t, n.as_str()), ("2000000000000000001", "group", ""));
        // globalId của chính mình → Cloud của tôi, map về uid số.
        let (id, t, _) = resolve_conversation("oneone/MG", 1, &gm, "MG", "me1");
        assert_eq!((id.as_str(), t), ("me1", "cloud"));
        // Bạn bè trong gmap → uid số + tên.
        let (id, t, n) = resolve_conversation("G1", 1, &gm, "MG", "me1");
        assert_eq!((id.as_str(), t, n.as_str()), ("u1", "user", "An"));
        // Bạn là OA (conv_type 3) dù nằm trong danh bạ.
        let gm_oa = gmap(&[("G7", "u7", "OA Shopee")]);
        let (id, t, _) = resolve_conversation("G7", 3, &gm_oa, "MG", "me1");
        assert_eq!((id.as_str(), t), ("u7", "oa"));
        // Người lạ không có trong gmap → giữ id gốc, suy theo protobuf.
        let (id, t, _) = resolve_conversation("oneone/GX", 1, &gm, "MG", "me1");
        assert_eq!((id.as_str(), t), ("GX", "user"));
        let (id, t, _) = resolve_conversation("GY", 9, &gm, "MG", "me1");
        assert_eq!((id.as_str(), t), ("GY", "unknown"));
        // id "0"/rỗng → loại.
        let (id, _, _) = resolve_conversation("0", 1, &gm, "MG", "me1");
        assert_eq!(id, "0");
    }

    #[test]
    fn conv_type_names_match_build_queries_assumption() {
        assert_eq!(conv_type_name(1), "user");
        assert_eq!(conv_type_name(2), "group");
        assert_eq!(conv_type_name(3), "oa");
        assert_eq!(conv_type_name(7), "unknown");
    }

    // -----------------------------------------------------------------------
    // save_partition: sync phải persist mọi partition — kể cả local-only
    // (không có trong gmap) — và không làm phình số chưa đọc.
    // -----------------------------------------------------------------------

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "zalo-app-sync-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sync_core(tag: &str) -> (AppCore, TempDir) {
        let dir = TempDir::new(tag);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = AppCore::new(dir.0.clone(), tx).expect("AppCore::new");
        core.ctx.lock().unwrap().uid = Some("me1".into());
        (core, dir)
    }

    fn text_msg(sender: &str, ts: u64, gid: &str, text: &str) -> proto::SyncMessage {
        proto::SyncMessage {
            sender_id: sender.to_string(),
            timestamp: ts,
            global_id: gid.to_string(),
            content: text.to_string(),
            msg_type: 0,
            ..Default::default()
        }
    }

    #[test]
    fn save_partition_persists_local_only_thread_and_keeps_unread_zero() {
        let (core, _dir) = sync_core("local-only");
        // Partition của người lạ — không có trong gmap → thread giữ globalId.
        let part = proto::Partition {
            id: "oneone/GX99".to_string(),
            messages: vec![
                text_msg("0", 1_000, "g1", "tin của mình"),
                text_msg("GX99", 2_000, "g2", "tin của họ"),
            ],
        };
        let saved = save_partition(&core, &part, &Default::default(), "MG");
        assert_eq!(saved, 2, "cả 2 tin phải được persist");

        // Thread local-only phải hiện trong registry với preview đúng.
        let row = core
            .db
            .conversations()
            .into_iter()
            .find(|r| r.id == "GX99")
            .expect("sync phải tạo thread local-only");
        assert_eq!(row.conv_type, "user");
        assert_eq!(row.last_ts, 2_000);
        assert_eq!(row.last_text, "tin của họ");
        // Sync là lịch sử: không được tự tăng unread (nguồn số đếm là mốc đọc
        // + tin realtime, tránh phình count khi sync lại).
        assert_eq!(row.unread, 0);

        // Tin nằm trong SQLite để history đọc offline.
        let hist = core.db.history("GX99", None, None, 10).expect("history");
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0]["from"], "me");
        assert_eq!(hist[1]["from"], "them");
    }

    #[test]
    fn save_partition_maps_cloud_partition_to_me_uid() {
        let (core, _dir) = sync_core("cloud");
        // Production (`start`) luôn map globalId của mình về uid số trong gmap.
        let mut gmap: HashMap<String, Friend> = HashMap::new();
        gmap.insert(
            "MG".to_string(),
            Friend {
                uid: "me1".to_string(),
                name: String::new(),
                is_friend: false,
            },
        );
        // Partition globalId của chính mình → "Cloud của tôi" theo uid số.
        let part = proto::Partition {
            id: "oneone/MG".to_string(),
            messages: vec![text_msg("0", 5_000, "g9", "ghi chú cho mình")],
        };
        let saved = save_partition(&core, &part, &gmap, "MG");
        assert_eq!(saved, 1);
        let row = core
            .db
            .conversations()
            .into_iter()
            .find(|r| r.id == "me1")
            .expect("cloud phải map về uid");
        assert_eq!(row.conv_type, "cloud");
        assert_eq!(row.last_text, "ghi chú cho mình");
        assert_eq!(row.last_ts, 5_000);
    }

    fn make_conv(id: &str, conv_type: u64, last_ts: u64) -> Conversation {
        Conversation {
            conv_id: id.to_string(),
            conv_type,
            last_ts,
            ..Default::default()
        }
    }

    #[test]
    fn build_queries_sorts_by_last_ts_desc_and_caps_chunk() {
        let convs = vec![
            make_conv("oneone/B", 1, 200),
            make_conv("oneone/A", 1, 500),
            make_conv("oneone/C", 1, 500), // cùng last_ts với A -> tie-break theo conv_id ASC
            make_conv("group/G1", 2, 900),
            make_conv("0", 1, 1_000),       // id "0" phải bị loại
            make_conv("oneone/Z", 1, 0),    // last_ts == 0 phải bị loại
            make_conv("oneone/DONE", 1, 999),
        ];
        let mut finished = HashSet::new();
        finished.insert("DONE".to_string());

        let q = build_queries(&convs, &HashMap::new(), &finished, 3);
        let parts: Vec<&str> = q.iter().map(|x| x.partition.as_str()).collect();
        assert_eq!(parts, vec!["group/G1", "oneone/A", "oneone/C"]);
        assert_eq!(q[0].to, 900);
        assert_eq!(q[1].to, 500);
        assert_eq!(q[2].to, 500);
    }

    #[test]
    fn build_queries_and_mark_round_finished_progress_across_chunks() {
        // 70 hội thoại có last_ts tăng dần từ 1..=70 (id "u01".."u70").
        let convs: Vec<Conversation> = (1..=70)
            .map(|i| make_conv(&format!("oneone/u{i:02}"), 1, i as u64 * 1000))
            .collect();
        let oldest = HashMap::new();
        let counts = HashMap::new();
        let mut finished = HashSet::new();

        // Đợt 0: lấy đúng 25 hội thoại mới nhất (u70..=u46).
        let chunk0 = build_queries(&convs, &oldest, &finished, 25);
        assert_eq!(chunk0.len(), 25);
        assert_eq!(chunk0.first().unwrap().partition, "oneone/u70");
        assert_eq!(chunk0.last().unwrap().partition, "oneone/u46");

        let round_to0: HashMap<String, i64> = chunk0
            .iter()
            .map(|q| (normalize_partition(&q.partition), q.to))
            .collect();
        mark_round_finished(&round_to0, &counts, &oldest, &mut finished);
        assert_eq!(
            finished.len(),
            25,
            "chỉ các key trong round_to được đánh dấu finished"
        );
        assert!(finished.contains("u70"));
        assert!(finished.contains("u46"));
        assert!(!finished.contains("u45"));
        assert!(!finished.contains("u01"));

        // Đợt 1: lấy đúng 40 hội thoại tiếp theo (u45..=u06).
        let chunk1 = build_queries(&convs, &oldest, &finished, 40);
        assert_eq!(chunk1.len(), 40);
        assert_eq!(chunk1.first().unwrap().partition, "oneone/u45");
        assert_eq!(chunk1.last().unwrap().partition, "oneone/u06");
        let round_to1: HashMap<String, i64> = chunk1
            .iter()
            .map(|q| (normalize_partition(&q.partition), q.to))
            .collect();
        mark_round_finished(&round_to1, &counts, &oldest, &mut finished);
        assert_eq!(finished.len(), 65);

        // Đợt 2: lấy 5 hội thoại cũ nhất còn lại (u05..=u01).
        let chunk2 = build_queries(&convs, &oldest, &finished, 40);
        assert_eq!(chunk2.len(), 5);
        assert_eq!(chunk2.first().unwrap().partition, "oneone/u05");
        assert_eq!(chunk2.last().unwrap().partition, "oneone/u01");
        let round_to2: HashMap<String, i64> = chunk2
            .iter()
            .map(|q| (normalize_partition(&q.partition), q.to))
            .collect();
        mark_round_finished(&round_to2, &counts, &oldest, &mut finished);
        assert_eq!(finished.len(), 70);

        // Hết hội thoại.
        assert!(build_queries(&convs, &oldest, &finished, FIRST_CHUNK_CONVS).is_empty());
    }

    #[test]
    fn build_queries_with_watermarks_skips_synced_and_fetches_delta_only() {
        let convs = vec![
            make_conv("oneone/SAME", 1, 1_000_000),   // full_synced & không có tin mới -> bỏ qua
            make_conv("oneone/DELTA", 1, 2_000_000),  // full_synced & có tin mới -> kéo từ max_ts - 60s
            make_conv("oneone/FRESH", 1, 3_000_000),  // chưa full_synced -> kéo full từ 0
        ];
        let oldest = HashMap::new();
        let finished = HashSet::new();
        let mut watermarks = HashMap::new();
        watermarks.insert("SAME".to_string(), (100_000, 1_000_000, true));
        watermarks.insert("DELTA".to_string(), (100_000, 1_500_000, true));
        watermarks.insert("FRESH".to_string(), (2_500_000, 2_900_000, false));

        let (qs, skipped, delta_cnt) =
            build_queries_with_watermarks(&convs, &oldest, &finished, &watermarks, 25);
        assert_eq!(skipped, vec!["SAME".to_string()]);
        assert_eq!(delta_cnt, 1);
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].partition, "oneone/FRESH");
        assert_eq!(qs[0].from, 0);
        assert_eq!(qs[0].to, 3_000_000);
        assert_eq!(qs[1].partition, "oneone/DELTA");
        assert_eq!(qs[1].from, 1_500_000 - DIFF_OVERLAP_MS);
        assert_eq!(qs[1].to, 2_000_000);
    }

    #[test]
    fn progress_json_moves_smoothly_across_chunks() {
        let mut st = Inner::default();
        st.running = true;
        st.phase = "message".into();
        st.convs = (0..100).map(|i| make_conv(&format!("u{i}"), 1, i + 1)).collect();

        // Đầu chunk 0 (25 hội thoại, 0 batch xong).
        for i in 0..25 {
            st.round_to.insert(format!("u{i}"), 100);
        }
        st.round_last = Some(9); // 10 batch
        let p0 = progress_json(&st)["percent"].as_u64().unwrap();
        assert_eq!(p0, 28);

        // Giữa chunk 0 (5/10 batch).
        for idx in 0..5 {
            st.round_seen.insert(idx);
        }
        let p1 = progress_json(&st)["percent"].as_u64().unwrap();
        assert!(p1 > p0, "percent phải tăng trong chunk 0: {p0} -> {p1}");

        // Sang đầu chunk 1 (25 hội thoại xong, 35 hội thoại mới, 0 batch xong).
        st.round_seen.clear();
        st.round_last = Some(9);
        st.round_to.clear();
        for i in 0..25 {
            st.finished.insert(format!("u{i}"));
        }
        for i in 25..60 {
            st.round_to.insert(format!("u{i}"), 100);
        }
        let p2 = progress_json(&st)["percent"].as_u64().unwrap();
        assert!(p2 >= p1, "percent không được tụt khi chuyển chunk: {p1} -> {p2}");

        // Hoàn tất.
        st.running = false;
        st.done = true;
        let p_done = progress_json(&st)["percent"].as_u64().unwrap();
        assert_eq!(p_done, 100);
    }

    #[test]
    fn message_content_labels_all_media_and_recommended_variants() {
        let gmap = HashMap::new();
        let make_msg = |msg_type: i32, content: &str| proto::SyncMessage {
            global_id: "1".into(),
            client_id: 1,
            msg_type,
            sender_id: "u1".into(),
            timestamp: 1000,
            content: content.into(),
            ..Default::default()
        };

        let (_, t_link) = message_content(
            &make_msg(12, r#"{"action":"recommened.link","href":"https://example.com"}"#),
            "chat.recommended",
            &gmap,
        );
        assert_eq!(t_link, "[Liên kết]");

        let (_, t_user) = message_content(
            &make_msg(12, r#"{"action":"recommened.user","params":"123"}"#),
            "chat.recommended",
            &gmap,
        );
        assert_eq!(t_user, "[Danh thiếp]");

        let (_, t_call) = message_content(
            &make_msg(12, r#"{"action":"recommened.misscall"}"#),
            "chat.recommended",
            &gmap,
        );
        assert_eq!(t_call, "[Cuộc gọi]");

        let (_, t_video) = message_content(
            &make_msg(44, r#"{"href":"https://example.com/a.mp4"}"#),
            "chat.video.msg",
            &gmap,
        );
        assert_eq!(t_video, "[Video]");

        let (_, t_doodle) = message_content(
            &make_msg(2, r#"{"href":"https://example.com/d.jpg"}"#),
            "chat.doodle",
            &gmap,
        );
        assert_eq!(t_doodle, "[Hình vẽ]");
    }

    #[tokio::test]
    #[ignore]
    async fn live_resolve_group_senders_and_repair_labels() {
        let dir = crate::default_data_dir().expect("data_dir");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::new(dir, tx).expect("core"));
        let sess = core.session_status().await;
        assert_eq!(
            sess.get("logged_in").and_then(Value::as_bool),
            Some(true),
            "cần tài khoản đang đăng nhập"
        );
        let convs_before = core.db.conversations().len();
        let unresolved_before = core.db.unresolved_sender_ids(None, 2000).len();
        let repaired = core.db.repair_synced_message_labels();
        let t0 = Instant::now();
        let resolved = core.resolve_unknown_senders(None, 1000).await;
        let unresolved_after = core.db.unresolved_sender_ids(None, 2000).len();
        let convs_after = core.db.conversations().len();
        println!(
            "[LIVE-RESOLVE] elapsed={:?} repaired_labels={} unresolved_before={} resolved={} unresolved_after={} convs_before={} convs_after={}",
            t0.elapsed(),
            repaired,
            unresolved_before,
            resolved,
            unresolved_after,
            convs_before,
            convs_after
        );
        // Kiểm tra mẫu tin nhắn trong Nhóm Cư Dân Phú Đông Premier (511554024108118419)
        if let Ok(hist) = core.db.history("511554024108118419", None, None, 20) {
            let mut names: Vec<String> = Vec::new();
            for m in &hist {
                if let Some(s) = m.get("sender").and_then(Value::as_str) {
                    if !s.is_empty() && !names.iter().any(|x| x == s) {
                        names.push(s.to_string());
                    }
                }
            }
            println!("[LIVE-RESOLVE] resident group sample senders: {:?}", names);
        }
        assert!(
            convs_after <= convs_before + 5,
            "không được phình bảng conversations khi giải mã thành viên nhóm ({convs_before} -> {convs_after})"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn live_run_full_sync_to_completion() {
        let dir = crate::default_data_dir().expect("data_dir");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(AppCore::new(dir, tx).expect("core"));
        let sess = core.session_status().await;
        assert_eq!(
            sess.get("logged_in").and_then(Value::as_bool),
            Some(true),
            "cần tài khoản đang đăng nhập"
        );
        // `session_status()` đã tự khởi động WS nếu phiên hợp lệ; đợi tối đa 10s.
        for i in 0..50 {
            if core.ws_ready() {
                break;
            }
            if i == 10 {
                crate::live::start(core.clone());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(core.ws_ready(), "WS chưa kết nối sau 10s");

        let t0 = Instant::now();
        let init = start(&core).await.expect("sync::start");
        println!("[LIVE-SYNC] started: {init}");

        let deadline = Instant::now() + Duration::from_secs(180);
        let mut last_log = String::new();
        let mut finished = false;
        while Instant::now() < deadline {
            while let Ok((ev, payload)) = rx.try_recv() {
                if ev == "sync-progress" {
                    let line = format!(
                        "phase={} pct={} msgs={} batches={} convs={} status={} done={} err={}",
                        payload["phase"],
                        payload["percent"],
                        payload["messages"],
                        payload["batches"],
                        payload["conversations"],
                        payload["status"],
                        payload["done"],
                        payload["error"],
                    );
                    if line != last_log {
                        println!("[LIVE-SYNC +{:.1}s] {line}", t0.elapsed().as_secs_f32());
                        last_log = line;
                    }
                }
            }
            let st = status(&core.sync).expect("sync::status");
            if st["done"].as_bool() == Some(true) || st["running"].as_bool() == Some(false) {
                println!("[LIVE-SYNC FINAL +{:.1}s] {st}", t0.elapsed().as_secs_f32());
                finished = true;
                assert!(
                    st["error"].is_null(),
                    "sync kết thúc có lỗi: {}",
                    st["error"]
                );
                assert_eq!(st["done"].as_bool(), Some(true), "sync chưa hoàn tất");
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if !finished {
            let _ = cancel(&core).await;
            panic!("sync timeout sau 180s");
        }
        let n_res = core.resolve_unknown_senders(None, 1000).await;
        println!("[LIVE-SYNC] resolved unknown senders after sync: {n_res}");
    }

    #[test]
    fn build_capped_message_request_enforces_hard_ws_byte_limit() {
        let convs: Vec<Conversation> = (1..=40)
            .map(|i| {
                make_conv(
                    &format!("oneone/26TNDJ1ISF3GGC0TDTE7B45Q9QNNP{i:03}"),
                    1,
                    1_700_000_000_000 + i,
                )
            })
            .collect();
        let ek = vec![0x11u8; 33];
        let ik = vec![0x22u8; 33];

        // 1) FIRST_CHUNK_CONVS hội thoại bình thường phải nằm gọn <= 3_600 byte không cần cắt.
        let q25 = build_queries(&convs, &HashMap::new(), &HashSet::new(), FIRST_CHUNK_CONVS);
        assert_eq!(q25.len(), FIRST_CHUNK_CONVS);
        let (kept25, body25) = build_capped_message_request(
            "0123456789abcdef0123456789abcdef",
            &ek,
            &ik,
            "my-linux-workstation",
            FIRST_CHUNK_PRIORITY,
            q25,
            1,
            "req_sync_msg_0",
            0,
            "short_temp_key_abc",
            MAX_SYNC_REQ_BYTES,
        );
        assert_eq!(kept25.len(), FIRST_CHUNK_CONVS);
        assert!(
            body25.len() <= MAX_SYNC_REQ_BYTES,
            "{} convs body={} vượt quá {}",
            FIRST_CHUNK_CONVS,
            body25.len(),
            MAX_SYNC_REQ_BYTES
        );

        // 2) 40 hội thoại + tempKey rất dài phải tự cắt bớt queries xuống <= MAX_SYNC_REQ_BYTES (>= 1 query).
        let q40 = build_queries(&convs, &HashMap::new(), &HashSet::new(), 40);
        assert_eq!(q40.len(), 40);
        let huge_temp_key = "K".repeat(800);
        let (kept40, body40) = build_capped_message_request(
            "0123456789abcdef0123456789abcdef",
            &ek,
            &ik,
            &"long-hostname-".repeat(10),
            FIRST_CHUNK_PRIORITY,
            q40,
            2,
            "req_sync_msg_1",
            1,
            &huge_temp_key,
            MAX_SYNC_REQ_BYTES,
        );
        assert!(!kept40.is_empty());
        assert!(kept40.len() < 40, "phải cắt bớt queries để nằm dưới 3_600 B");
        assert!(
            body40.len() <= MAX_SYNC_REQ_BYTES,
            "body={} vẫn vượt ngưỡng {}",
            body40.len(),
            MAX_SYNC_REQ_BYTES
        );
    }

    #[test]
    fn cap_recent_conversations_limits_to_max_sync_convs_most_recent() {
        let mut convs: Vec<Conversation> = (1..=320)
            .map(|i| make_conv(&format!("oneone/u{i:03}"), 1, i as u64 * 1000))
            .collect();
        convs.push(make_conv("oneone/dead", 1, 0));
        convs.push(make_conv("0", 1, 9_999_999));

        let mut full_convs = convs.clone();
        cap_recent_conversations(&mut convs, MAX_SYNC_CONVS, false);
        assert_eq!(convs.len(), MAX_SYNC_CONVS);
        assert_eq!(convs.first().unwrap().conv_id, "oneone/u320");
        assert_eq!(convs.last().unwrap().conv_id, "oneone/u071");

        // Khi `full_mode = true` (`start_full`), giữ trọn 320 hội thoại hợp lệ (vẫn lọc dead/0).
        cap_recent_conversations(&mut full_convs, MAX_SYNC_CONVS, true);
        assert_eq!(full_convs.len(), 320);
        assert_eq!(full_convs.first().unwrap().conv_id, "oneone/u320");
        assert_eq!(full_convs.last().unwrap().conv_id, "oneone/u001");
    }

    #[test]
    fn prepare_partition_batch_preserves_sender_uid_extracts_delete_ids_and_maps_types() {
        assert_eq!(msg_type_name(44), "chat.video.msg");
        assert_eq!(msg_type_name(19), "chat.video.msg");
        assert_eq!(msg_type_name(14), "chat.ecard");

        let gm = gmap(&[("GID_SENDER_1", "1000888", "Minh Nguyễn")]);
        let part = proto::Partition {
            id: "group/500001".to_string(),
            messages: vec![
                proto::SyncMessage {
                    sender_id: "GID_SENDER_1".to_string(),
                    timestamp: 1_000,
                    global_id: "m_keep".to_string(),
                    client_id: 111,
                    content: r#"{"action":"action.open.reminder","title":"Họp 9h"}"#.to_string(),
                    msg_type: 0,
                    ..Default::default()
                },
                proto::SyncMessage {
                    sender_id: "GID_SENDER_1".to_string(),
                    timestamp: 2_000,
                    global_id: "m_del_target".to_string(),
                    client_id: 222,
                    content: "tin sẽ bị xoá".to_string(),
                    msg_type: 0,
                    ..Default::default()
                },
                proto::SyncMessage {
                    sender_id: "0".to_string(),
                    timestamp: 3_000,
                    global_id: "m_del_notice".to_string(),
                    client_id: 333,
                    content: r#"[{"globalDelMsgId":"m_del_target","clientDelMsgId":"222"}]"#
                        .to_string(),
                    msg_type: 33, // chat.delete
                    ..Default::default()
                },
            ],
        };

        let (thread, rows, conv_upd) =
            prepare_partition_batch(&part, &gm, "ME_GLOBAL", "999999").expect("prepared");
        assert_eq!(thread, "500001");
        assert_eq!(rows.len(), 3);

        // 1) `sender` hiển thị tên thật nhưng `sender_uid` bảo toàn UID số gốc; thẻ reminder tự nâng lên `chat.ecard`.
        assert_eq!(rows[0].sender, "Minh Nguyễn");
        assert_eq!(rows[0].sender_uid, "1000888");
        assert_eq!(rows[0].msg_type, "chat.ecard");

        // 2) Bản ghi `chat.delete` (33) trích xuất đủ `delete_ids` và không lọt vào preview `conv_upd`.
        assert_eq!(rows[2].msg_type, "chat.delete");
        assert_eq!(
            rows[2].delete_ids,
            vec!["m_del_target".to_string(), "222".to_string()]
        );
        assert_eq!(rows[2].sender_uid, "999999");

        let upd = conv_upd.expect("conv_upd");
        assert_eq!(
            upd.last_msg_id, "m_keep",
            "preview phải bỏ qua cả dòng chat.delete lẫn tin m_del_target đã bị xoá trong cùng partition"
        );
    }

    #[tokio::test]
    async fn maybe_finish_round_skips_release_between_message_chunks_and_releases_once_at_end() {
        let (core, _dir) = sync_core("multi-chunk-release");
        let core = Arc::new(core);
        let (ws_tx, mut ws_rx) = mpsc::unbounded_channel();
        core.set_ws_out(ws_tx);

        let ik = new_keypair().expect("ik");
        // 130 hội thoại -> chia thành 5 gói (28, 28, 28, 28, 18):
        // 4 gói đầu được gửi chuẩn bị UPFRONT cùng lúc; gói 5 chỉ bơm khi gói 0 hoàn tất!
        let convs: Vec<Conversation> = (1..=130)
            .map(|i| make_conv(&format!("oneone/u{i:03}"), 1, i as u64 * 1000))
            .collect();

        {
            let mut st = core.sync.lock().unwrap();
            st.running = true;
            st.phase = "conversation".into();
            st.sync_id = "sid_conv".into();
            st.ik = Some(ik);
            st.convs = convs;
            st.sync_type = 0;
            st.temp_key = "tk_qr".into();
            st.ussidx = 1;
            st.round_last = Some(0);
            st.round_seen.insert(0);
        }

        // Kết thúc pha conversation -> release conv + gửi chuẩn bị trước 4 gói đầu (0..3)!
        maybe_finish_round(&core, &core.sync, "sid_conv")
            .await
            .expect("conversation -> message pipeline");

        let mut sent_init = Vec::new();
        while let Ok(frame) = ws_rx.try_recv() {
            sent_init.push(frame);
        }
        let init_reqs: Vec<Value> = sent_init
            .iter()
            .filter(|(cmd, _, _)| *cmd == core_sync::CMD_SYNC_REQUEST)
            .map(|(_, _, b)| {
                assert!(b.len() <= MAX_SYNC_REQ_BYTES);
                serde_json::from_str::<Value>(b).unwrap()
            })
            .collect();
        assert_eq!(
            init_reqs.len(),
            MAX_OPEN_MESSAGE_SIDS,
            "phải gửi chuẩn bị trước đúng {} gói tin nhắn",
            MAX_OPEN_MESSAGE_SIDS
        );
        assert_eq!(init_reqs[0]["data"]["tempKey"], "tk_qr");
        assert_eq!(init_reqs[1]["data"]["tempKey"], "");
        assert_eq!(init_reqs[0]["data"]["syncType"], 0);
        assert_eq!(init_reqs[1]["data"]["syncType"], 0);
        assert_eq!(init_reqs[0]["data"]["ussidx"], 1);
        assert_eq!(init_reqs[1]["data"]["ussidx"], 2);
        assert_eq!(init_reqs[3]["data"]["ussidx"], 4);

        let sid0 = init_reqs[0]["data"]["syncId"].as_str().unwrap().to_string();
        let sid1 = init_reqs[1]["data"]["syncId"].as_str().unwrap().to_string();
        let sid2 = init_reqs[2]["data"]["syncId"].as_str().unwrap().to_string();
        let sid3 = init_reqs[3]["data"]["syncId"].as_str().unwrap().to_string();

        // Gói 0 xong (còn gói 4 trong pending_chunks) -> retire sid0 bằng RELEASE_OUTDATED (3)
        // + lập tức gửi CMD_SYNC_REQUEST cho gói 4 (18 hội thoại cuối).
        {
            let mut st = core.sync.lock().unwrap();
            let s = st.sessions.get_mut(&sid0).unwrap();
            s.round_last = Some(0);
            s.round_seen.insert(0);
        }
        maybe_finish_round(&core, &core.sync, &sid0)
            .await
            .expect("chunk 0 done -> pump chunk 4");

        let mut sent_after_0 = Vec::new();
        while let Ok(frame) = ws_rx.try_recv() {
            sent_after_0.push(frame);
        }
        let rel0: Vec<Value> = sent_after_0
            .iter()
            .filter(|(cmd, _, _)| *cmd == core_sync::CMD_SYNC_RELEASE)
            .map(|(_, _, b)| serde_json::from_str::<Value>(b).unwrap())
            .collect();
        assert_eq!(rel0.len(), 1);
        assert_eq!(rel0[0]["data"]["syncId"], sid0);
        assert_eq!(rel0[0]["data"]["reason"], core_sync::RELEASE_OUTDATED);
        let req4: Vec<Value> = sent_after_0
            .iter()
            .filter(|(cmd, _, _)| *cmd == core_sync::CMD_SYNC_REQUEST)
            .map(|(_, _, b)| serde_json::from_str::<Value>(b).unwrap())
            .collect();
        assert_eq!(req4.len(), 1);
        assert_eq!(req4[0]["data"]["req"]["queries"].as_array().unwrap().len(), 18);
        let sid4 = req4[0]["data"]["syncId"].as_str().unwrap().to_string();

        // Hoàn tất các gói còn lại (1, 2, 3, 4) -> chỉ gửi RELEASE_SUCCESS 1 lần duy nhất ở cuối!
        for sid in [&sid1, &sid2, &sid3] {
            {
                let mut st = core.sync.lock().unwrap();
                let s = st.sessions.get_mut(sid).unwrap();
                s.round_last = Some(0);
                s.round_seen.insert(0);
            }
            maybe_finish_round(&core, &core.sync, sid).await.unwrap();
        }
        let mut sent_mid = Vec::new();
        while let Ok(frame) = ws_rx.try_recv() {
            sent_mid.push(frame);
        }
        assert!(
            !sent_mid.iter().any(|(cmd, _, _)| *cmd == core_sync::CMD_SYNC_RELEASE),
            "không được release trước khi gói cuối xong: {sent_mid:?}"
        );

        {
            let mut st = core.sync.lock().unwrap();
            let s = st.sessions.get_mut(&sid4).unwrap();
            s.round_last = Some(0);
            s.round_seen.insert(0);
        }
        maybe_finish_round(&core, &core.sync, &sid4)
            .await
            .expect("all chunks done");

        let mut sent_final = Vec::new();
        while let Ok(frame) = ws_rx.try_recv() {
            sent_final.push(frame);
        }
        let releases: Vec<Value> = sent_final
            .iter()
            .filter(|(cmd, _, _)| *cmd == core_sync::CMD_SYNC_RELEASE)
            .map(|(_, _, b)| serde_json::from_str::<Value>(b).unwrap())
            .collect();
        assert_eq!(releases.len(), 4);
        assert_eq!(releases[0]["data"]["reason"], core_sync::RELEASE_OUTDATED);
        assert_eq!(releases[1]["data"]["reason"], core_sync::RELEASE_OUTDATED);
        assert_eq!(releases[2]["data"]["reason"], core_sync::RELEASE_OUTDATED);
        assert_eq!(releases[3]["data"]["reason"], core_sync::RELEASE_SUCCESS);
        let st = core.sync.lock().unwrap();
        assert!(st.done && !st.running);
        assert_eq!(st.final_finished_count, 130);
        assert_eq!(progress_json(&st)["finished_conversations"], 130);
        assert_eq!(progress_json(&st)["conversations"], 130);
        assert!(st.convs.is_empty(), "convs phải được giải phóng sau khi sync xong");
        assert!(st.sessions.is_empty(), "sessions phải được giải phóng sau khi sync xong");
        assert!(st.finished.is_empty(), "finished set phải được giải phóng sau khi sync xong");
    }

    #[test]
    fn clear_runtime_buffers_frees_collections_and_keeps_summary() {
        let mut st = Inner::default();
        st.done = true;
        st.running = false;
        st.status = "Đồng bộ xong: 42 tin nhắn".into();
        st.messages = 42;
        st.convs.push(make_conv("oneone/u1", 1, 1000));
        st.finished.insert("oneone/u1".into());
        st.oldest.insert("oneone/u1".into(), 500);
        st.counts.insert("oneone/u1".into(), 42);
        st.watermarks.insert("oneone/u1".into(), (500, 1000, true));
        st.record = Some(vec![1, 2, 3]);
        st.session_order.push("sid1".into());

        st.clear_runtime_buffers();
        assert!(st.convs.is_empty());
        assert!(st.gmap.is_empty());
        assert!(st.sessions.is_empty());
        assert!(st.session_order.is_empty());
        assert!(st.oldest.is_empty());
        assert!(st.counts.is_empty());
        assert!(st.finished.is_empty());
        assert!(st.watermarks.is_empty());
        assert!(st.record.is_none());

        let pj = progress_json(&st);
        assert_eq!(pj["done"], true);
        assert_eq!(pj["percent"], 100);
        assert_eq!(pj["messages"], 42);
        assert_eq!(pj["conversations"], 1);
        assert_eq!(pj["finished_conversations"], 1);
        assert_eq!(pj["status"], "Đồng bộ xong: 42 tin nhắn");
    }

    #[test]
    fn message_content_preserves_mentions_from_property_ext_and_attaches() {
        let gm = gmap(&[("GID_AN_32CHARS_00000000000000000", "100002", "An")]);

        // 1) mentions trong `meta.property.ext` (JSON object chứa `mentions`) với globalId cần phân giải.
        let m1 = proto::SyncMessage {
            global_id: "m1".into(),
            client_id: 101,
            msg_type: 0,
            sender_id: "u1".into(),
            timestamp: 1000,
            content: "Chào @An nhé".into(),
            meta: Some(proto::MetaData {
                property: Some(proto::Properties {
                    ext: r#"{"mentions":[{"uid":"GID_AN_32CHARS_00000000000000000","pos":5,"len":3,"type":0}]}"#
                        .into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (c1, t1) = message_content(&m1, "webchat", &gm);
        assert_eq!(t1, "Chào @An nhé");
        let v1: Value = serde_json::from_str(&c1).unwrap();
        assert_eq!(v1["mentions"][0]["uid"], "100002");
        assert_eq!(v1["mentions"][0]["pos"], 5);
        assert_eq!(v1["mentions"][0]["len"], 3);

        // 2) mentions trong `meta.attaches[0].params`.
        let m2 = proto::SyncMessage {
            global_id: "m2".into(),
            client_id: 102,
            msg_type: 0,
            sender_id: "u1".into(),
            timestamp: 2000,
            content: "@All họp".into(),
            meta: Some(proto::MetaData {
                attaches: vec![proto::Attach {
                    params: r#"{"mentions":[{"uid":"-1","pos":0,"len":4,"type":1}]}"#.into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let (c2, t2) = message_content(&m2, "webchat", &gm);
        assert_eq!(t2, "@All họp");
        let v2: Value = serde_json::from_str(&c2).unwrap();
        assert_eq!(v2["mentions"][0]["uid"], "-1");
        assert_eq!(v2["mentions"][0]["type"], 1);

        // 3) mentions trực tiếp trong field 2 (`meta.mentions`) của Sync2.MetaData với globalId cần phân giải.
        let m3 = proto::SyncMessage {
            msg_type: 0,
            sender_id: "u1".into(),
            timestamp: 3000,
            content: "Nhờ @An kiểm tra".into(),
            meta: Some(proto::MetaData {
                mentions: vec![proto::Mention {
                    uid: "GID_AN_32CHARS_00000000000000000".into(),
                    pos: 4,
                    len: 3,
                    mention_type: 0,
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let (c3, t3) = message_content(&m3, "webchat", &gm);
        assert_eq!(t3, "Nhờ @An kiểm tra");
        let v3: Value = serde_json::from_str(&c3).unwrap();
        assert_eq!(v3["mentions"][0]["uid"], "100002");
        assert_eq!(v3["mentions"][0]["pos"], 4);
        assert_eq!(v3["mentions"][0]["len"], 3);
    }

    #[test]
    fn oa_page_and_group_partitions_normalize_resolve_and_query_without_double_prefix() {
        assert_eq!(normalize_partition("oa/OA_GID_1"), "OA_GID_1");
        assert_eq!(normalize_partition("page/PAGE_GID_2"), "PAGE_GID_2");
        assert_eq!(normalize_partition("group/GRP_GID_3"), "GRP_GID_3");

        let gm = gmap(&[
            ("OA_GID_1", "555111", "Tiêm chủng Long Châu"),
            ("GRP_GID_3", "888333", "Nhóm Cư Dân Phú Đông"),
        ]);
        let (oa_id, oa_t, oa_n) = resolve_conversation("oa/OA_GID_1", 3, &gm, "MG", "me1");
        assert_eq!((oa_id.as_str(), oa_t, oa_n.as_str()), ("555111", "oa", "Tiêm chủng Long Châu"));

        let (g_id, g_t, g_n) = resolve_conversation("group/GRP_GID_3", 2, &gm, "MG", "me1");
        assert_eq!((g_id.as_str(), g_t, g_n.as_str()), ("888333", "group", "Nhóm Cư Dân Phú Đông"));

        let convs = vec![
            Conversation {
                conv_id: "oa/OA_GID_1".into(),
                conv_type: 3,
                last_ts: 9000,
                ..Default::default()
            },
            Conversation {
                conv_id: "page/PAGE_GID_2".into(),
                conv_type: 3,
                last_ts: 8000,
                ..Default::default()
            },
        ];
        let (qs, _, _) = build_queries_with_watermarks(
            &convs,
            &HashMap::new(),
            &HashSet::new(),
            &HashMap::new(),
            10,
        );
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].partition, "oa/OA_GID_1", "không được ghép kép thành oneone/oa/...");
        assert_eq!(qs[1].partition, "page/PAGE_GID_2", "không được ghép kép thành oneone/page/...");
    }
}
