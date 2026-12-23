//! Điều phối khoá thiết bị Mic & Camera cục bộ giữa các tiến trình/cửa sổ Zalux (đa nền tảng).
//!
//! Mục tiêu (ROADMAP #6 / Issue #34):
//! - Chỉ mở thiết bị khi thực sự đang gọi hoặc kiểm tra thiết bị và giải phóng ngay khi kết thúc.
//! - Ngăn xung đột/treo thiết bị độc quyền (đặc biệt V4L2 trên Linux & DirectShow trên Windows)
//!   khi người dùng mở 2–3 tài khoản Zalux song song.
//! - Dùng cặp tệp khoá kernel `File::try_lock()` (`<key>.lock`) + siêu dữ liệu JSON tách riêng
//!   (`<key>.meta.json`) để:
//!   - Tự giải phóng tức thì ở mức OS kernel nếu tiến trình crash (0% khoá mồ côi).
//!   - Không bao giờ bị lỗi mandatory read-lock của Windows khi cửa sổ khác đọc tên tài khoản đang giữ thiết bị.
//!   - Hỗ trợ chuyển giao (handoff) camera mượt giữa các cửa sổ Zalux qua hook IPC.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaDeviceKind {
    Camera,
    Microphone,
}

impl MediaDeviceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Camera => "camera",
            Self::Microphone => "microphone",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaDeviceHolder {
    pub kind: String,
    pub device: String,
    pub profile_id: String,
    pub profile_label: String,
    pub pid: u32,
    pub acquired_ms: i64,
    pub token: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaDeviceBusy {
    pub kind: MediaDeviceKind,
    pub device: String,
    pub holder: Option<Box<MediaDeviceHolder>>,
}

impl MediaDeviceBusy {
    pub fn holder_profile_id(&self) -> &str {
        self.holder
            .as_deref()
            .map(|h| h.profile_id.as_str())
            .unwrap_or("")
    }

    pub fn holder_name(&self) -> &str {
        self.holder
            .as_deref()
            .map(|h| {
                let lbl = h.profile_label.trim();
                if lbl.is_empty() {
                    h.profile_id.as_str()
                } else {
                    lbl
                }
            })
            .unwrap_or("")
    }
}

/// RAII lease cho thiết bị Mic/Camera. Giải phóng khoá ngay khi `Drop`.
pub struct MediaDeviceLease {
    _lock_file: File,
    meta_path: PathBuf,
    token: u64,
}

impl Drop for MediaDeviceLease {
    fn drop(&mut self) {
        // Chỉ xoá meta nếu vẫn thuộc đúng token của lease này.
        let same_token = fs::read(&self.meta_path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<MediaDeviceHolder>(&raw).ok())
            .is_some_and(|m| m.token == self.token && m.pid == std::process::id());
        if same_token {
            let _ = fs::remove_file(&self.meta_path);
        }
        // `_lock_file` drop ngay sau đây → OS kernel tự động nhả khoá `.lock`.
    }
}

type HandoffHook = Box<dyn Fn(MediaDeviceKind, &str) -> bool + Send + Sync>;

static HANDOFF_HOOK: OnceLock<Mutex<Option<HandoffHook>>> = OnceLock::new();
static LEASE_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

/// Đăng ký callback yêu cầu cửa sổ Zalux khác giải phóng thiết bị (vd gửi `RELEASE_CAMERA` qua IPC).
pub fn set_handoff_hook<F>(hook: F)
where
    F: Fn(MediaDeviceKind, &str) -> bool + Send + Sync + 'static,
{
    let slot = HANDOFF_HOOK.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = slot.lock() {
        *g = Some(Box::new(hook));
    }
}

fn invoke_handoff_hook(kind: MediaDeviceKind, holder_profile_id: &str) -> bool {
    let Some(slot) = HANDOFF_HOOK.get() else {
        return false;
    };
    let Ok(g) = slot.lock() else {
        return false;
    };
    let Some(hook) = g.as_ref() else {
        return false;
    };
    hook(kind, holder_profile_id)
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn locks_dir(root: &Path) -> PathBuf {
    crate::profile::runtime_dir(root).join("media-locks")
}

fn canonical_device_key(kind: MediaDeviceKind, device: &str) -> String {
    let norm = device.trim().to_ascii_lowercase();
    let effective = if norm.is_empty() { "default" } else { norm.as_str() };
    let mut hasher = Sha256::new();
    hasher.update(kind.as_str().as_bytes());
    hasher.update(b":");
    hasher.update(effective.as_bytes());
    let digest = hasher.finalize();
    let hex = crate::vault::encode_hex(&digest[..8]);
    format!("{}-{hex}", kind.as_str())
}

fn lock_and_meta_paths(root: &Path, kind: MediaDeviceKind, device: &str) -> (PathBuf, PathBuf) {
    let dir = locks_dir(root);
    let key = canonical_device_key(kind, device);
    (
        dir.join(format!("{key}.lock")),
        dir.join(format!("{key}.meta.json")),
    )
}

fn write_meta_atomic(path: &Path, holder: &MediaDeviceHolder) {
    let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), holder.token));
    if let Ok(raw) = serde_json::to_vec(holder) {
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
        {
            if f.write_all(&raw).is_ok() {
                drop(f);
                if fs::rename(&tmp, path).is_err() {
                    let _ = fs::remove_file(path);
                    let _ = fs::rename(&tmp, path);
                }
                crate::vault::set_file_mode_0600(path);
            } else {
                let _ = fs::remove_file(&tmp);
            }
        }
    }
}

/// Tên hiển thị thân thiện của hồ sơ hiện tại dùng khi ghi metadata khoá thiết bị.
pub fn current_profile_display_label(root: &Path) -> String {
    let pid = crate::profile::active_profile_id();
    let reg = crate::profile::load_registry(root);
    for (idx, entry) in reg.profiles.iter().enumerate() {
        if entry.id == pid {
            return entry.best_name(idx + 1, false);
        }
    }
    pid.to_string()
}

/// Thử chiếm quyền dùng thiết bị Mic/Camera cục bộ (non-blocking).
pub fn try_acquire_device(
    root: &Path,
    kind: MediaDeviceKind,
    device: &str,
    profile_id: &str,
    profile_label: &str,
) -> Result<MediaDeviceLease, MediaDeviceBusy> {
    let dir = locks_dir(root);
    if fs::create_dir_all(&dir).is_ok() {
        crate::vault::set_dir_mode_0700(&dir);
    }
    let (lock_path, meta_path) = lock_and_meta_paths(root, kind, device);
    let file = match OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
    {
        Ok(f) => f,
        Err(_) => {
            // Không tạo được tệp khoá trên hệ thống đọc-chỉ → không chặn người dùng gọi.
            return Err(MediaDeviceBusy {
                kind,
                device: device.to_string(),
                holder: None,
            });
        }
    };
    crate::vault::set_file_mode_0600(&lock_path);

    match file.try_lock() {
        Ok(()) => {
            let token = LEASE_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
            let holder = MediaDeviceHolder {
                kind: kind.as_str().to_string(),
                device: device.to_string(),
                profile_id: profile_id.to_string(),
                profile_label: profile_label.to_string(),
                pid: std::process::id(),
                acquired_ms: now_unix_ms(),
                token,
            };
            write_meta_atomic(&meta_path, &holder);
            Ok(MediaDeviceLease {
                _lock_file: file,
                meta_path,
                token,
            })
        }
        Err(fs::TryLockError::WouldBlock) => {
            let holder = fs::read(&meta_path)
                .ok()
                .and_then(|raw| serde_json::from_slice::<MediaDeviceHolder>(&raw).ok())
                .map(Box::new);
            Err(MediaDeviceBusy {
                kind,
                device: device.to_string(),
                holder,
            })
        }
        Err(_) => Err(MediaDeviceBusy {
            kind,
            device: device.to_string(),
            holder: None,
        }),
    }
}

/// Kiểm tra thiết bị có đang bị một **cửa sổ Zalux khác** giữ hay không (không chiếm khoá).
/// Dùng khi quét danh sách thiết bị (`probe_v4l2_is_ir`) để không mở đụng `/dev/videoN` đang phát trực tiếp.
pub fn is_device_held_by_other_profile(
    root: &Path,
    kind: MediaDeviceKind,
    device: &str,
    self_profile_id: &str,
) -> bool {
    let (lock_path, meta_path) = lock_and_meta_paths(root, kind, device);
    let Ok(file) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(fs::TryLockError::WouldBlock) => {
            let holder = fs::read(&meta_path)
                .ok()
                .and_then(|raw| serde_json::from_slice::<MediaDeviceHolder>(&raw).ok());
            match holder {
                Some(h) => h.profile_id != self_profile_id || h.pid != std::process::id(),
                None => true,
            }
        }
        Err(_) => false,
    }
}

/// Chiếm quyền dùng thiết bị; nếu đang bận ở một hồ sơ khác và `allow_handoff = true`,
/// gửi yêu cầu nhả thiết bị (`RELEASE_CAMERA`) và chờ tối đa ~700ms để chuyển giao mượt không xung đột V4L2/DirectShow.
pub fn acquire_device_with_handoff(
    root: &Path,
    kind: MediaDeviceKind,
    device: &str,
    profile_id: &str,
    profile_label: &str,
    allow_handoff: bool,
) -> Result<MediaDeviceLease, MediaDeviceBusy> {
    match try_acquire_device(root, kind, device, profile_id, profile_label) {
        Ok(lease) => Ok(lease),
        Err(busy) => {
            if !allow_handoff {
                return Err(busy);
            }
            let holder_id = busy.holder_profile_id().to_string();
            if holder_id.is_empty() || holder_id == profile_id {
                return Err(busy);
            }
            if !invoke_handoff_hook(kind, &holder_id) {
                return Err(busy);
            }
            for _ in 0..14 {
                std::thread::sleep(Duration::from_millis(50));
                if let Ok(lease) =
                    try_acquire_device(root, kind, device, profile_id, profile_label)
                {
                    return Ok(lease);
                }
            }
            try_acquire_device(root, kind, device, profile_id, profile_label)
        }
    }
}

/// Tiện ích chiếm quyền dùng thiết bị cho hồ sơ hiện tại (tự tra `root_data_dir()` & nhãn hồ sơ).
pub fn acquire_for_current_profile(
    kind: MediaDeviceKind,
    device: &str,
    allow_handoff: bool,
) -> Result<Option<MediaDeviceLease>, MediaDeviceBusy> {
    let Ok(root) = crate::root_data_dir() else {
        return Ok(None);
    };
    let profile_id = crate::profile::active_profile_id();
    let label = current_profile_display_label(&root);
    acquire_device_with_handoff(&root, kind, device, profile_id, &label, allow_handoff).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zalux-medialock-test-{tag}-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn camera_lease_blocks_concurrent_acquisition_and_releases_on_drop() {
        let root = temp_root("cam");
        let lease1 = try_acquire_device(
            &root,
            MediaDeviceKind::Camera,
            "/dev/video0",
            "default",
            "Cá nhân",
        )
        .expect("first acquire succeeds");

        // Cửa sổ thứ 2 thử mở cùng camera → phải nhận Busy kèm tên hồ sơ đang giữ.
        let busy = try_acquire_device(
            &root,
            MediaDeviceKind::Camera,
            "/dev/video0",
            "profile-2",
            "Công việc",
        )
        .err()
        .expect("second acquire must report busy");
        assert_eq!(busy.kind, MediaDeviceKind::Camera);
        assert_eq!(busy.holder_profile_id(), "default");
        assert_eq!(busy.holder_name(), "Cá nhân");
        assert!(is_device_held_by_other_profile(
            &root,
            MediaDeviceKind::Camera,
            "/dev/video0",
            "profile-2"
        ));

        // Thiết bị khác (mic hoặc camera khác) vẫn mở song song bình thường.
        let _mic = try_acquire_device(
            &root,
            MediaDeviceKind::Microphone,
            "default",
            "profile-2",
            "Công việc",
        )
        .expect("mic lease independent from camera");
        let _cam2 = try_acquire_device(
            &root,
            MediaDeviceKind::Camera,
            "/dev/video2",
            "profile-2",
            "Công việc",
        )
        .expect("distinct camera path independent");

        // Khi kết thúc gọi / thả lease1 → cửa sổ thứ 2 chiếm lại ngay lập tức.
        drop(lease1);
        let lease2 = try_acquire_device(
            &root,
            MediaDeviceKind::Camera,
            "/dev/video0",
            "profile-2",
            "Công việc",
        )
        .expect("re-acquire succeeds immediately after drop");
        drop(lease2);

        let _ = fs::remove_dir_all(&root);
    }
}
