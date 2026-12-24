//! Quản lý tải theo yêu cầu (on-demand) và xác thực toàn vẹn mô hình AI tách nền webcam
//! MediaPipe Selfie Segmentation Landscape (ONNX, Apache-2.0, ~451 KB).
//!
//! - Chỉ tải qua HTTPS khi người dùng lần đầu bật làm mờ/thay phông nền.
//! - Xác thực đúng kích thước byte + mã băm SHA-256 trước khi ghi nguyên tử vào
//!   `<shell_data_dir>/models/webcam/selfie_segmentation_landscape.onnx`.
//! - Chạy hoàn toàn cục bộ 100% Pure Rust (`tract-onnx` trong `zalo-media`); không gửi khung hình
//!   ra mạng.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use sha2::{Digest, Sha256};

static DOWNLOAD_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub const SELFIE_SEG_MODEL_FILE: &str = "selfie_segmentation_landscape.onnx";
pub const SELFIE_SEG_MODEL_URL: &str =
    "https://huggingface.co/onnx-community/mediapipe_selfie_segmentation_landscape/resolve/main/onnx/model.onnx";
pub const SELFIE_SEG_MODEL_BYTES: u64 = 462_338;
pub const SELFIE_SEG_MODEL_SHA256: &str =
    "7a0adcfdb1715d3b0ff0f61486d8a181c33f4a208343a5abfccbc6540e872d24";

/// Thư mục chứa mô hình tách nền webcam (`<shell_data_dir>/models/webcam`).
pub fn model_dir() -> PathBuf {
    crate::system::window_state::shell_data_dir()
        .join("models")
        .join("webcam")
}

/// Đường dẫn đầy đủ tệp mô hình tách nền mặc định (Pure Rust `tract-onnx`).
pub fn model_path() -> PathBuf {
    model_dir().join(SELFIE_SEG_MODEL_FILE)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Xác thực kích thước + SHA-256 của tệp mô hình tách nền.
pub fn verify_selfie_model_bytes(bytes: &[u8]) -> bool {
    bytes.len() as u64 == SELFIE_SEG_MODEL_BYTES
        && sha256_hex(bytes).eq_ignore_ascii_case(SELFIE_SEG_MODEL_SHA256)
}

/// Kiểm tra nhanh tệp mô hình tách nền đã có sẵn trên đĩa đúng dung lượng chưa.
pub fn is_model_installed() -> bool {
    model_path()
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() == SELFIE_SEG_MODEL_BYTES)
}

/// Đảm bảo mô hình tách nền đã được tải và xác thực SHA-256.
/// Khoá singleflight đảm bảo nhiều lượt gọi đồng thời dùng chung một lượt tải và không tranh chấp
/// tệp tạm `.part`.
pub async fn ensure_model_installed() -> Result<PathBuf, String> {
    let _guard = DOWNLOAD_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;

    let dest = model_path();
    if is_model_installed() {
        if let Ok(existing) = tokio::fs::read(&dest).await {
            if verify_selfie_model_bytes(&existing) {
                return Ok(dest);
            }
        }
        let _ = tokio::fs::remove_file(&dest).await;
    }

    let dir = model_dir();
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("không tạo được thư mục mô hình webcam: {e}"))?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(45))
        .user_agent(concat!("Zalux/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("lỗi khởi tạo HTTP tải mô hình: {e}"))?;

    let resp = client
        .get(SELFIE_SEG_MODEL_URL)
        .send()
        .await
        .map_err(|e| format!("không tải được mô hình tách nền (kiểm tra mạng): {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "máy chủ trả lỗi HTTP {} khi tải mô hình tách nền",
            resp.status().as_u16()
        ));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("lỗi đọc dữ liệu mô hình tách nền: {e}"))?;
    if !verify_selfie_model_bytes(&bytes) {
        return Err("tệp mô hình tách nền không khớp chữ ký SHA-256 kỳ vọng".into());
    }

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        "{SELFIE_SEG_MODEL_FILE}.part.{}.{seq}",
        std::process::id()
    ));
    tokio::fs::write(&tmp, &bytes)
        .await
        .map_err(|e| format!("không ghi được tệp tạm mô hình tách nền: {e}"))?;
    if let Err(e) = tokio::fs::rename(&tmp, &dest).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(format!("không lưu được tệp mô hình tách nền: {e}"));
    }
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_rejects_corrupted_or_wrong_size_bytes() {
        assert!(!verify_selfie_model_bytes(&[]));
        assert!(!verify_selfie_model_bytes(&vec![0u8; SELFIE_SEG_MODEL_BYTES as usize]));
        assert!(model_path().ends_with("models/webcam/selfie_segmentation_landscape.onnx"));
    }
}
