//! Quản lý đa hồ sơ cô lập (App-level Profile Sandbox — Cá nhân & Công việc).
//!
//! Kiến trúc & ranh giới bắt buộc:
//! - **Giới hạn cứng tối đa 3 hồ sơ (`MAX_PROFILES = 3`)** phục vụ nhu cầu chính đáng (Cá nhân / Công việc).
//! - Hồ sơ mặc định (`"default"`) giữ nguyên thư mục dữ liệu gốc (`<root_data_dir>`) và khoá
//!   OS Keyring cũ (`master_key_v1`) để tương thích ngược 100% với người dùng hiện tại.
//! - Các hồ sơ phụ (`profile-2`, `profile-3` hoặc ID hợp lệ `[a-z0-9_-]{1,32}`) chạy dưới dạng
//!   tiến trình độc lập (`zalux-r --profile <id>`) với thư mục dữ liệu cô lập hoàn toàn tại
//!   `<root_data_dir>/profiles/<id>/` và namespace khoá OS Keyring riêng biệt.
//! - Không hỗ trợ proxy riêng từng hồ sơ, giả mạo fingerprint thiết bị hay tự động hoá xuyên tài khoản;
//!   mọi quyền mở rộng (như AI Agent Bridge trong tương lai) luôn cô lập theo từng hồ sơ (mặc định TẮT).
//! - `profiles.json` chỉ lưu siêu dữ liệu hiển thị không nhạy cảm (`id`, `label`, `display_name`, `uid`)
//!   — **tuyệt đối không** lưu secret, cookie, token hay mã PIN.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

/// Mã hồ sơ mặc định (tương thích ngược 100% với dữ liệu single-profile hiện có).
pub const DEFAULT_PROFILE_ID: &str = "default";

/// Giới hạn cứng số hồ sơ tối đa trên một máy (Anti-Abuse — Cá nhân / Công việc).
pub const MAX_PROFILES: usize = 3;

static ACTIVE_PROFILE_ID: OnceLock<String> = OnceLock::new();
static LIVE_GUARD: OnceLock<Mutex<Option<ProfileLiveGuard>>> = OnceLock::new();

/// Giữ khoá tệp kernel (`alive-<profile_id>.lock`) xuyên suốt vòng đời tiến trình để các cửa sổ
/// Zalux khác phát hiện chính xác hồ sơ nào đang chạy (tự giải phóng ngay khi tiến trình thoát/crash).
pub struct ProfileLiveGuard {
    _lock_file: File,
    status_path: PathBuf,
}

impl Drop for ProfileLiveGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.status_path);
    }
}

/// Kiểm tra và chuẩn hoá mã hồ sơ (`--profile <id>`).
/// Chỉ chấp nhận `[a-z0-9_-]{1,32}`, bắt đầu bằng chữ/số ASCII, không path traversal / tên thiết bị Windows.
pub fn validate_profile_id(raw: &str) -> Result<String, String> {
    let id = raw.trim().to_ascii_lowercase();
    if id.is_empty() || id.len() > 32 {
        return Err("Mã hồ sơ phải dài từ 1 đến 32 ký tự.".to_string());
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err("Mã hồ sơ phải bắt đầu bằng chữ cái hoặc chữ số ASCII.".to_string());
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'-' | b'_'))
    {
        return Err("Mã hồ sơ chỉ được chứa chữ thường a-z, chữ số 0-9, '-' và '_'.".to_string());
    }
    if is_reserved_windows_name(&id) {
        return Err(format!("Mã hồ sơ '{id}' trùng tên hệ thống không hợp lệ."));
    }
    Ok(id)
}

fn is_reserved_windows_name(id: &str) -> bool {
    matches!(
        id,
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

/// Khởi tạo hồ sơ đang chạy cho tiến trình hiện tại (chỉ gọi 1 lần ngay đầu `main()`).
pub fn init_active_profile(profile_id: &str) -> Result<&'static str, String> {
    let clean = validate_profile_id(profile_id)?;
    let _ = ACTIVE_PROFILE_ID.set(clean);
    Ok(active_profile_id())
}

/// Mã hồ sơ đang hoạt động của tiến trình hiện tại (mặc định `"default"`).
pub fn active_profile_id() -> &'static str {
    ACTIVE_PROFILE_ID
        .get()
        .map(String::as_str)
        .unwrap_or(DEFAULT_PROFILE_ID)
}

/// `true` nếu tiến trình đang chạy ở hồ sơ mặc định (`"default"`).
pub fn is_default_profile() -> bool {
    active_profile_id() == DEFAULT_PROFILE_ID
}

/// Đường dẫn thư mục dữ liệu cô lập cho một hồ sơ cụ thể:
/// - `"default"` → `<root>` (giữ nguyên 100% tương thích ngược)
/// - `<id>` → `<root>/profiles/<id>`
pub fn profile_data_dir(root: &Path, profile_id: &str) -> PathBuf {
    let clean = profile_id.trim();
    if clean.is_empty() || clean == DEFAULT_PROFILE_ID {
        root.to_path_buf()
    } else {
        root.join("profiles").join(clean)
    }
}

/// Thư mục runtime dùng chung giữa các tiến trình Zalux (chứa file trạng thái & khoá thiết bị cục bộ).
pub fn runtime_dir(root: &Path) -> PathBuf {
    root.join("runtime")
}

/// Một mục hồ sơ trong `profiles.json` (chỉ chứa siêu dữ liệu không nhạy cảm).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileEntry {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub created_ms: i64,
    #[serde(default)]
    pub last_used_ms: i64,
}

impl ProfileEntry {
    pub fn default_entry(now_ms: i64) -> Self {
        Self {
            id: DEFAULT_PROFILE_ID.to_string(),
            label: String::new(),
            display_name: String::new(),
            uid: String::new(),
            created_ms: now_ms,
            last_used_ms: now_ms,
        }
    }

    /// Tên hiển thị thân thiện (ưu tiên `display_name` Zalo → `label` → tên ngắn theo mã hồ sơ).
    pub fn best_name(&self, index_1_based: usize, is_en: bool) -> String {
        let dn = self.display_name.trim();
        if !dn.is_empty() {
            return dn.to_string();
        }
        let lbl = self.label.trim();
        if !lbl.is_empty() {
            return lbl.to_string();
        }
        if self.id == DEFAULT_PROFILE_ID {
            if is_en {
                "Main account".to_string()
            } else {
                "Tài khoản chính".to_string()
            }
        } else if is_en {
            format!("Account {index_1_based}")
        } else {
            format!("Tài khoản {index_1_based}")
        }
    }
}

/// Danh bạ các hồ sơ cục bộ (`<root>/profiles.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRegistry {
    #[serde(default = "registry_version")]
    pub version: u32,
    #[serde(default)]
    pub profiles: Vec<ProfileEntry>,
}

fn registry_version() -> u32 {
    1
}

/// Trạng thái runtime gọn nhẹ của một hồ sơ đang chạy (`<root>/runtime/status-<id>.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeStatus {
    pub profile_id: String,
    pub pid: u32,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub unread: i64,
    #[serde(default)]
    pub in_call: bool,
    #[serde(default)]
    pub updated_ms: i64,
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn registry_path(root: &Path) -> PathBuf {
    root.join("profiles.json")
}

fn registry_lock_path(root: &Path) -> PathBuf {
    root.join("profiles.lock")
}

fn alive_lock_path(root: &Path, profile_id: &str) -> PathBuf {
    runtime_dir(root).join(format!("alive-{profile_id}.lock"))
}

fn runtime_status_path(root: &Path, profile_id: &str) -> PathBuf {
    runtime_dir(root).join(format!("status-{profile_id}.json"))
}

fn acquire_registry_lock(root: &Path) -> Result<File, String> {
    fs::create_dir_all(root).map_err(|e| format!("tạo thư mục gốc {}: {e}", root.display()))?;
    crate::vault::set_dir_mode_0700(root);
    let path = registry_lock_path(root);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("mở khoá danh bạ hồ sơ: {e}"))?;
    file.lock()
        .map_err(|e| format!("khoá danh bạ hồ sơ thất bại: {e}"))?;
    Ok(file)
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("tạo thư mục {}: {e}", parent.display()))?;
        crate::vault::set_dir_mode_0700(parent);
    }
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), seq));
    let raw = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(&tmp)
        .map_err(|e| format!("mở tệp tạm {}: {e}", tmp.display()))?;
    f.write_all(&raw)
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("ghi tệp tạm {}: {e}", tmp.display()))?;
    drop(f);
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(path);
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("đổi tên {}: {e}", path.display())
        })?;
    }
    crate::vault::set_file_mode_0600(path);
    Ok(())
}

fn normalize_registry(mut reg: ProfileRegistry) -> ProfileRegistry {
    let now = now_unix_ms();
    let mut out: Vec<ProfileEntry> = Vec::with_capacity(MAX_PROFILES);
    let mut default_entry: Option<ProfileEntry> = None;

    for mut item in reg.profiles.drain(..) {
        let Ok(clean_id) = validate_profile_id(&item.id) else {
            continue;
        };
        item.id = clean_id;
        if item.id == DEFAULT_PROFILE_ID {
            if default_entry.is_none() {
                default_entry = Some(item);
            }
            continue;
        }
        if out.iter().any(|e| e.id == item.id) {
            continue;
        }
        out.push(item);
    }

    let mut final_list = Vec::with_capacity(MAX_PROFILES);
    final_list.push(default_entry.unwrap_or_else(|| ProfileEntry::default_entry(now)));
    for item in out.into_iter().take(MAX_PROFILES.saturating_sub(1)) {
        final_list.push(item);
    }
    ProfileRegistry {
        version: registry_version(),
        profiles: final_list,
    }
}

/// Đọc danh bạ hồ sơ từ `<root>/profiles.json`. Luôn đảm bảo có hồ sơ `"default"` và không vượt `MAX_PROFILES`.
pub fn load_registry(root: &Path) -> ProfileRegistry {
    let path = registry_path(root);
    let parsed = fs::read(&path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<ProfileRegistry>(&raw).ok())
        .unwrap_or_default();
    normalize_registry(parsed)
}

/// Đảm bảo `profile_id` hợp lệ và nằm trong danh bạ (nếu chưa có thì đăng ký mới, tôn trọng giới hạn cứng 3 hồ sơ).
pub fn ensure_profile_registered(root: &Path, profile_id: &str) -> Result<ProfileEntry, String> {
    let clean = validate_profile_id(profile_id)?;
    let _lock = acquire_registry_lock(root)?;
    let mut reg = load_registry(root);
    let now = now_unix_ms();

    if let Some(existing) = reg.profiles.iter_mut().find(|p| p.id == clean) {
        existing.last_used_ms = now;
        let cloned = existing.clone();
        let _ = write_json_atomic(&registry_path(root), &reg);
        return Ok(cloned);
    }

    if reg.profiles.len() >= MAX_PROFILES {
        return Err(format!(
            "Zalux giới hạn tối đa {MAX_PROFILES} hồ sơ trên một thiết bị."
        ));
    }

    let entry = ProfileEntry {
        id: clean.clone(),
        label: String::new(),
        display_name: String::new(),
        uid: String::new(),
        created_ms: now,
        last_used_ms: now,
    };
    reg.profiles.push(entry.clone());
    let dir = profile_data_dir(root, &clean);
    fs::create_dir_all(&dir).map_err(|e| format!("tạo thư mục hồ sơ {}: {e}", dir.display()))?;
    crate::vault::set_dir_mode_0700(&dir);
    write_json_atomic(&registry_path(root), &reg)?;
    Ok(entry)
}

/// Cấp phát một hồ sơ phụ mới (`profile-2` hoặc `profile-3`). Báo lỗi nếu đã đạt giới hạn cứng `MAX_PROFILES`.
pub fn allocate_new_profile(root: &Path) -> Result<ProfileEntry, String> {
    let _lock = acquire_registry_lock(root)?;
    let mut reg = load_registry(root);
    if reg.profiles.len() >= MAX_PROFILES {
        return Err(format!(
            "Đã đạt giới hạn tối đa {MAX_PROFILES} tài khoản trên một máy."
        ));
    }
    let next_id = ["profile-2", "profile-3", "profile-4"]
        .into_iter()
        .find(|cand| !reg.profiles.iter().any(|p| p.id == *cand))
        .ok_or_else(|| format!("Đã đạt giới hạn tối đa {MAX_PROFILES} tài khoản."))?;

    let now = now_unix_ms();
    let entry = ProfileEntry {
        id: next_id.to_string(),
        label: String::new(),
        display_name: String::new(),
        uid: String::new(),
        created_ms: now,
        last_used_ms: now,
    };
    reg.profiles.push(entry.clone());
    let dir = profile_data_dir(root, &entry.id);
    fs::create_dir_all(&dir).map_err(|e| format!("tạo thư mục hồ sơ {}: {e}", dir.display()))?;
    crate::vault::set_dir_mode_0700(&dir);
    write_json_atomic(&registry_path(root), &reg)?;
    Ok(entry)
}

/// Cập nhật tên hiển thị & `uid` không nhạy cảm của hồ sơ trong `profiles.json` sau khi đăng nhập / đổi tên / đăng xuất.
pub fn update_profile_identity(
    root: &Path,
    profile_id: &str,
    uid: &str,
    display_name: &str,
) -> Result<(), String> {
    let clean = validate_profile_id(profile_id)?;
    let _lock = acquire_registry_lock(root)?;
    let mut reg = load_registry(root);
    let now = now_unix_ms();
    let uid_trim = uid.trim();
    let name_trim = display_name.trim();
    if let Some(entry) = reg.profiles.iter_mut().find(|p| p.id == clean) {
        if entry.uid == uid_trim && entry.display_name == name_trim {
            return Ok(());
        }
        entry.uid = uid_trim.to_string();
        entry.display_name = name_trim.to_string();
        entry.last_used_ms = now;
        write_json_atomic(&registry_path(root), &reg)?;
    }
    Ok(())
}

/// Xoá một hồ sơ phụ (từ chối xoá `"default"` hoặc hồ sơ đang mở):
/// dọn mục trong `profiles.json`, xoá thư mục `<root>/profiles/<id>` và xoá khoá OS Keyring tương ứng.
pub fn remove_profile(root: &Path, profile_id: &str) -> Result<(), String> {
    let clean = validate_profile_id(profile_id)?;
    if clean == DEFAULT_PROFILE_ID {
        return Err("Không thể xoá hồ sơ mặc định.".to_string());
    }
    if is_profile_live(root, &clean) {
        return Err("Hãy đóng cửa sổ của tài khoản này trước khi xoá hồ sơ.".to_string());
    }
    let _lock = acquire_registry_lock(root)?;
    let mut reg = load_registry(root);
    let before = reg.profiles.len();
    reg.profiles.retain(|p| p.id != clean);
    if reg.profiles.len() == before {
        return Err("Không tìm thấy hồ sơ cần xoá.".to_string());
    }
    write_json_atomic(&registry_path(root), &reg)?;

    let dir = profile_data_dir(root, &clean);
    if dir != root && dir.exists() {
        let _ = fs::remove_dir_all(&dir);
    }
    let _ = fs::remove_file(runtime_status_path(root, &clean));
    let _ = fs::remove_file(alive_lock_path(root, &clean));
    crate::vault::delete_profile_master_key(&clean);
    Ok(())
}

/// Đánh dấu tiến trình hiện tại đang chạy cho `profile_id` bằng khoá tệp kernel.
/// Khoá tự động giải phóng ngay khi tiến trình kết thúc hoặc crash.
pub fn acquire_live_marker(root: &Path, profile_id: &str) -> Result<(), String> {
    let clean = validate_profile_id(profile_id)?;
    let rt = runtime_dir(root);
    fs::create_dir_all(&rt).map_err(|e| format!("tạo thư mục runtime: {e}"))?;
    crate::vault::set_dir_mode_0700(&rt);

    let lock_path = alive_lock_path(root, &clean);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("mở khoá trạng thái hồ sơ: {e}"))?;
    crate::vault::set_file_mode_0600(&lock_path);
    let _ = file.try_lock();

    let guard = ProfileLiveGuard {
        _lock_file: file,
        status_path: runtime_status_path(root, &clean),
    };
    let slot = LIVE_GUARD.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = slot.lock() {
        *g = Some(guard);
    }
    Ok(())
}

/// Giải phóng sớm cờ sống và xoá file trạng thái runtime khi thoát sạch.
pub fn release_live_marker() {
    if let Some(slot) = LIVE_GUARD.get() {
        if let Ok(mut g) = slot.lock() {
            *g = None;
        }
    }
}

/// Kiểm tra hồ sơ `profile_id` có đang chạy ở một tiến trình Zalux sống hay không.
pub fn is_profile_live(root: &Path, profile_id: &str) -> bool {
    let Ok(clean) = validate_profile_id(profile_id) else {
        return false;
    };
    if clean == active_profile_id() {
        if let Some(slot) = LIVE_GUARD.get() {
            if slot.lock().map(|g| g.is_some()).unwrap_or(false) {
                return true;
            }
        }
    }
    let lock_path = alive_lock_path(root, &clean);
    let Ok(file) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            // Không ai giữ khoá → tiến trình đã kết thúc.
            let _ = file.unlock();
            false
        }
        Err(fs::TryLockError::WouldBlock) => true,
        Err(_) => false,
    }
}

/// Ghi trạng thái runtime mới nhất của hồ sơ đang chạy (`unread`, `display_name`, `uid`, `in_call`).
pub fn write_runtime_status(root: &Path, status: &RuntimeStatus) -> Result<(), String> {
    let clean = validate_profile_id(&status.profile_id)?;
    let path = runtime_status_path(root, &clean);
    let mut s = status.clone();
    s.profile_id = clean;
    s.pid = std::process::id();
    s.updated_ms = now_unix_ms();
    write_json_atomic(&path, &s)
}

/// Đọc danh sách trạng thái runtime của mọi hồ sơ **đang thực sự sống** (tự bỏ qua tệp cũ sau crash).
pub fn list_live_statuses(root: &Path) -> Vec<RuntimeStatus> {
    let reg = load_registry(root);
    let mut out = Vec::with_capacity(reg.profiles.len());
    for entry in &reg.profiles {
        if !is_profile_live(root, &entry.id) {
            continue;
        }
        let path = runtime_status_path(root, &entry.id);
        let st = fs::read(&path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<RuntimeStatus>(&raw).ok())
            .unwrap_or_else(|| RuntimeStatus {
                profile_id: entry.id.clone(),
                pid: 0,
                display_name: entry.display_name.clone(),
                uid: entry.uid.clone(),
                unread: 0,
                in_call: false,
                updated_ms: 0,
            });
        out.push(st);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zalux-profile-test-{tag}-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validate_profile_id_accepts_safe_and_rejects_traversal() {
        assert_eq!(validate_profile_id("default").unwrap(), "default");
        assert_eq!(validate_profile_id("Work_2").unwrap(), "work_2");
        assert_eq!(validate_profile_id("profile-2").unwrap(), "profile-2");

        for bad in [
            "",
            "   ",
            "../etc",
            "a/b",
            "a\\b",
            "-leading",
            ".hidden",
            "has space",
            "con",
            "nul",
            "com1",
            "a123456789012345678901234567890123",
        ] {
            assert!(validate_profile_id(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn profile_data_dir_isolates_secondary_and_preserves_default() {
        let root = PathBuf::from("/home/u/.local/share/me.zalo.lite.unofficial");
        assert_eq!(profile_data_dir(&root, "default"), root);
        assert_eq!(
            profile_data_dir(&root, "profile-2"),
            root.join("profiles").join("profile-2")
        );
    }

    #[test]
    fn registry_enforces_hard_limit_of_three_profiles() {
        let root = temp_root("cap3");
        let reg0 = load_registry(&root);
        assert_eq!(reg0.profiles.len(), 1);
        assert_eq!(reg0.profiles[0].id, DEFAULT_PROFILE_ID);

        let p2 = allocate_new_profile(&root).expect("profile 2");
        assert_eq!(p2.id, "profile-2");
        assert!(root.join("profiles").join("profile-2").is_dir());

        let p3 = allocate_new_profile(&root).expect("profile 3");
        assert_eq!(p3.id, "profile-3");
        assert!(root.join("profiles").join("profile-3").is_dir());

        // Cố tạo hồ sơ thứ 4 qua allocate hoặc CLI đều phải bị từ chối cứng.
        assert!(allocate_new_profile(&root).is_err());
        assert!(ensure_profile_registered(&root, "profile-4").is_err());

        // Hồ sơ đã đăng ký vẫn mở lại được bình thường.
        let existing = ensure_profile_registered(&root, "profile-2").expect("existing ok");
        assert_eq!(existing.id, "profile-2");

        // Cập nhật tên hiển thị & UID (không chứa secret).
        update_profile_identity(&root, "profile-2", "123456", "Công việc").unwrap();
        let reg = load_registry(&root);
        assert_eq!(reg.profiles.len(), 3);
        let found = reg.profiles.iter().find(|p| p.id == "profile-2").unwrap();
        assert_eq!(found.uid, "123456");
        assert_eq!(found.display_name, "Công việc");

        // Không cho phép xoá hồ sơ default.
        assert!(remove_profile(&root, "default").is_err());

        // Xoá hồ sơ phụ giải phóng 1 slot và xoá thư mục cô lập.
        remove_profile(&root, "profile-2").unwrap();
        assert!(!root.join("profiles").join("profile-2").exists());
        let reg_after = load_registry(&root);
        assert_eq!(reg_after.profiles.len(), 2);

        // Có thể tạo lại hồ sơ mới sau khi xoá.
        let p_new = allocate_new_profile(&root).expect("slot freed");
        assert_eq!(p_new.id, "profile-2");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn manual_profiles_json_tamper_cannot_exceed_max_profiles() {
        let root = temp_root("tamper");
        let fake = serde_json::json!({
            "version": 1,
            "profiles": [
                { "id": "default" },
                { "id": "p2" },
                { "id": "p3" },
                { "id": "p4" },
                { "id": "p5" },
                { "id": "../evil" }
            ]
        });
        fs::write(registry_path(&root), fake.to_string()).unwrap();
        let reg = load_registry(&root);
        assert_eq!(reg.profiles.len(), MAX_PROFILES);
        let ids: Vec<&str> = reg.profiles.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["default", "p2", "p3"]);
        let _ = fs::remove_dir_all(&root);
    }
}
