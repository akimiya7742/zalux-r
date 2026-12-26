//! Cấu hình debug cuộc gọi đi — đổi trên UI là test ngay, không cần build lại.
//!
//! File: `<data_dir>/call-debug.json`. `call_engine` đọc lại MỖI cuộc gọi đi
//! nên sửa file (qua UI hoặc tay) có hiệu lực ngay cuộc gọi kế tiếp.
//! `key_mode`:
//! - `auto` (mặc định): session response làm TX; RX ưu tiên answer `srtpKey`,
//!   rồi tới `sessId` answer nếu khác ours, fallback ours.
//! - `force_ours`: chỉ dùng ours session (bỏ qua key phía callee).
//! - `force_peer_sess`: ép dùng `sessId` answer cho cả TX/RX.
//! - `force_answer_srtp`: ép dùng answer `srtpKey` (fail rõ nếu answer không có).
//! - `force_custom`: ép dùng `custom_key` (phải >= 30 ký tự).
//! - `try_all`: primary = answer key (nếu có) else peer sess else ours;
//!   đồng thời nhồi `custom_key` vào candidates để transport tự lock.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CallDebugConfig {
    pub key_mode: String,
    pub custom_key: String,
    pub verbose_answer: bool,
}

impl Default for CallDebugConfig {
    fn default() -> Self {
        Self {
            key_mode: "auto".into(),
            custom_key: String::new(),
            verbose_answer: true,
        }
    }
}

impl CallDebugConfig {
    pub fn normalized(&self) -> Self {
        let mode = match self.key_mode.as_str() {
            "auto" | "force_ours" | "force_peer_sess" | "force_answer_srtp" | "force_custom"
            | "try_all" => self.key_mode.clone(),
            _ => "auto".into(),
        };
        Self {
            key_mode: mode,
            custom_key: self.custom_key.trim().to_string(),
            verbose_answer: self.verbose_answer,
        }
    }
}

pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join("call-debug.json")
}

pub fn load(data_dir: &Path) -> CallDebugConfig {
    std::fs::read_to_string(path(data_dir))
        .ok()
        .and_then(|s| serde_json::from_str::<CallDebugConfig>(&s).ok())
        .map(|c| c.normalized())
        .unwrap_or_default()
}

pub fn save(data_dir: &Path, cfg: &CallDebugConfig) -> Result<(), String> {
    let cfg = cfg.normalized();
    let _ = std::fs::create_dir_all(data_dir);
    let s = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
    std::fs::write(path(data_dir), s).map_err(|e| e.to_string())
}

/// Đọc N dòng cuối `call.log` để hiện ngay trên panel debug.
pub fn tail_log(data_dir: &Path, lines: usize) -> String {
    let p = data_dir.join("call.log");
    let Ok(text) = std::fs::read_to_string(&p) else {
        return "(chưa có call.log — hãy gọi 1 cuộc)".into();
    };
    let all: Vec<&str> = text.lines().collect();
    let n = lines.max(5).min(300);
    let start = all.len().saturating_sub(n);
    all[start..].join("\n")
}
