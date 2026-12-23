//! Kho khoá bảo mật đa nền tảng (Envelope Encryption — Linux / macOS / Windows).
//!
//! - Chỉ lưu **duy nhất 1 `master_key` 32 byte (64 ký tự hex)** trong OS Keyring
//!   (`GNOME Keyring`/`KWallet` trên Linux, `Apple Keychain` trên macOS,
//!   `Credential Manager` trên Windows — an toàn tuyệt đối dưới hạn mức 2560B của Windows).
//! - Từ `master_key`, dùng `HKDF-SHA256` dẫn xuất:
//!   - `session_key` (`info = "session-v1"`) để mã hoá `{secret_key, cookies}` bằng **AES-256-GCM**
//!     (AAD = `uid`) ngay trong `session.json`.
//!   - `db_key(uid)` (`info = "db-v1:<uid>"`) làm khoá raw 256-bit cho **SQLCipher**
//!     (`accounts/<uid>/zalo-lite.db`).
//! - Băm mật mã ẩn hội thoại bằng **Argon2id** (tương thích ngược xác thực & tự nâng cấp MD5 cũ).
//! - Siết chặt quyền thư mục (`0700`) / tệp nhạy cảm & log (`0600`) trên Unix và xoá tệp cookie cũ tồn đọng.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

const KEYRING_SERVICE_BASE: &str = "me.zalo.lite.unofficial";
const MASTER_KEY_USER_BASE: &str = "master_key_v1";
const HKDF_SALT: &[u8] = b"zalux-r-vault-v1";
const ARGON2_PREFIX: &str = "argon2id$";

/// Namespace dịch vụ OS Keyring tách riêng theo từng hồ sơ:
/// - `"default"` giữ nguyên `"me.zalo.lite.unofficial"` (tương thích ngược 100%).
/// - Hồ sơ phụ dùng `"me.zalo.lite.unofficial.profile.<id>"`.
pub fn keyring_service_for_profile(profile_id: &str) -> String {
    let clean = profile_id.trim();
    if clean.is_empty() || clean == crate::profile::DEFAULT_PROFILE_ID {
        KEYRING_SERVICE_BASE.to_string()
    } else {
        format!("{KEYRING_SERVICE_BASE}.profile.{clean}")
    }
}

/// Tên khoá `master_key` trong OS Keyring tách riêng theo từng hồ sơ.
pub fn master_key_user_for_profile(profile_id: &str) -> String {
    let clean = profile_id.trim();
    if clean.is_empty() || clean == crate::profile::DEFAULT_PROFILE_ID {
        MASTER_KEY_USER_BASE.to_string()
    } else {
        format!("{MASTER_KEY_USER_BASE}.{clean}")
    }
}

/// Xoá `master_key` trong OS Keyring của một hồ sơ phụ khi người dùng xoá hồ sơ đó.
pub fn delete_profile_master_key(profile_id: &str) {
    let clean = profile_id.trim();
    if clean.is_empty() || clean == crate::profile::DEFAULT_PROFILE_ID {
        return;
    }
    #[cfg(not(test))]
    {
        let service = keyring_service_for_profile(clean);
        let user = master_key_user_for_profile(clean);
        if let Ok(entry) = keyring::Entry::new(&service, &user) {
            let _ = entry.delete_credential();
        }
    }
}

#[cfg(not(test))]
static WARNED_VAULT: AtomicBool = AtomicBool::new(false);
#[cfg(not(test))]
static MASTER_KEY_CACHE: OnceLock<Mutex<Option<[u8; 32]>>> = OnceLock::new();
/// Cờ tường minh cho phép lưu phiên/CSDL dạng không mã hoá khi OS Keyring không khả dụng.
/// Mặc định `false` ở bản sản phẩm (chỉ giữ phiên trong RAM + cảnh báo UI, 0% âm thầm hạ cấp plaintext).
/// Trong `#[cfg(test)]` mặc định `true` để tương thích các test đĩa cục bộ không có Keyring thật.
static ALLOW_UNENCRYPTED_STORAGE: AtomicBool = AtomicBool::new(cfg!(test));
static KEYRING_UNAVAILABLE_REASON: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn reason_lock() -> &'static Mutex<Option<String>> {
    KEYRING_UNAVAILABLE_REASON.get_or_init(|| Mutex::new(None))
}

/// Bật/tắt quyền lưu trữ không mã hoá khi OS Keyring vắng mặt (chỉ bật khi người dùng chủ động xác nhận).
pub fn set_allow_unencrypted_storage(allow: bool) {
    ALLOW_UNENCRYPTED_STORAGE.store(allow, Ordering::Release);
}

/// Kiểm tra xem người dùng có chủ động cho phép lưu không mã hoá khi OS Keyring không khả dụng hay không.
pub fn allow_unencrypted_storage() -> bool {
    if ALLOW_UNENCRYPTED_STORAGE.load(Ordering::Acquire) {
        return true;
    }
    #[cfg(not(test))]
    if std::env::var("ZALUX_ALLOW_UNENCRYPTED_STORAGE")
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false)
    {
        return true;
    }
    false
}

/// Lý do gần nhất khiến OS Keyring không khả dụng (`None` khi Keyring hoạt động bình thường).
pub fn keyring_unavailable_reason() -> Option<String> {
    reason_lock().lock().ok().and_then(|g| g.clone())
}

#[cfg(not(test))]
fn record_keyring_unavailable(reason: Option<String>) {
    if let Ok(mut g) = reason_lock().lock() {
        *g = reason;
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SessionSecretsPayload {
    secret_key: String,
    cookies: String,
}

#[cfg(not(test))]
fn cache_lock() -> &'static Mutex<Option<[u8; 32]>> {
    MASTER_KEY_CACHE.get_or_init(|| Mutex::new(None))
}

#[cfg(not(test))]
fn warn_vault_once(err: &str) {
    record_keyring_unavailable(Some(err.to_string()));
    if !WARNED_VAULT.swap(true, Ordering::Relaxed) {
        eprintln!(
            "[vault] OS Keyring không khả dụng ({err}); giữ phiên ở chế độ an toàn chỉ lưu RAM \
             (không tự ý ghi secret/CSDL dạng rõ xuống đĩa). Bật gnome-keyring/KWallet/Credential Manager \
             hoặc chủ động bật tuỳ chọn lưu không mã hoá trong Cài đặt."
        );
    }
}

pub fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).map_err(|e| format!("CSPRNG lỗi: {e}"))?;
    Ok(buf)
}

pub fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    let s = hex.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Logic lõi đọc/khởi tạo `master_key` 256-bit không bao giờ tự ý ghi đè khoá hiện hữu:
/// - `read_entry` trả `Ok(Some(hex))`: giải mã 64-hex; nếu hỏng định dạng → trả `Err(...)`,
///   **TUYỆT ĐỐI KHÔNG** gọi `write_entry` ghi đè khoá đã lưu trong OS Keyring!
/// - `read_entry` trả `Ok(None)` (chỉ khi `keyring::Error::NoEntry`): sinh CSPRNG 32B mới và lưu.
/// - `read_entry` trả `Err(e)` (Keyring bị khoá / lỗi DBus / lỗi IO): trả `Err(e)`, không ghi đè.
pub fn load_or_create_master_key_with(
    read_entry: impl FnOnce() -> Result<Option<String>, String>,
    write_entry: impl FnOnce(&str) -> Result<(), String>,
) -> Result<[u8; 32], String> {
    match read_entry()? {
        Some(hex) => decode_hex(&hex)
            .and_then(|v| <[u8; 32]>::try_from(v).ok())
            .ok_or_else(|| {
                "master_key_v1 trong OS Keyring hỏng định dạng (cần đúng 64 ký tự hex) — từ chối ghi đè khoá hiện hữu"
                    .to_string()
            }),
        None => {
            let fresh = random_bytes::<32>()?;
            let hex_fresh = encode_hex(&fresh);
            write_entry(&hex_fresh)?;
            Ok(fresh)
        }
    }
}

/// Đọc hoặc khởi tạo `master_key` 256-bit trong OS Keyring, trả `Result` chi tiết khi lỗi.
pub fn try_load_or_create_master_key() -> Result<[u8; 32], String> {
    #[cfg(test)]
    {
        return Err("OS Keyring bị vô hiệu hoá trong #[cfg(test)]".to_string());
    }

    #[cfg(not(test))]
    {
        if let Ok(g) = cache_lock().lock() {
            if let Some(k) = *g {
                return Ok(k);
            }
        }
        let profile_id = crate::profile::active_profile_id();
        let service = keyring_service_for_profile(profile_id);
        let user = master_key_user_for_profile(profile_id);
        let entry = keyring::Entry::new(&service, &user).map_err(|e| e.to_string())?;
        let key = load_or_create_master_key_with(
            || match entry.get_password() {
                Ok(hex) => Ok(Some(hex)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(e) => Err(e.to_string()),
            },
            |hex_fresh| entry.set_password(hex_fresh).map_err(|e| e.to_string()),
        )?;
        if let Ok(mut g) = cache_lock().lock() {
            *g = Some(key);
        }
        record_keyring_unavailable(None);
        Ok(key)
    }
}

/// Đọc hoặc khởi tạo `master_key` 256-bit duy nhất trong OS Keyring (cache trong RAM suốt phiên chạy).
/// Trong `#[cfg(test)]` không bao giờ chạm OS Keyring thật để tránh làm bẩn keyring máy dev.
pub fn load_or_create_master_key() -> Option<[u8; 32]> {
    #[cfg(test)]
    {
        return None;
    }

    #[cfg(not(test))]
    {
        match try_load_or_create_master_key() {
            Ok(k) => Some(k),
            Err(e) => {
                warn_vault_once(&e);
                None
            }
        }
    }
}

/// Dẫn xuất khoá 256-bit từ `master_key` theo ngữ cảnh `info` bằng HKDF-SHA256.
pub fn derive_subkey(master: &[u8; 32], info: &[u8]) -> [u8; 32] {
    let hk = Hkdf::<Sha256>::new(Some(HKDF_SALT), master);
    let mut okm = [0u8; 32];
    // HKDF-SHA256 luôn chấp nhận độ dài output 32 byte (<< 255 * 32).
    hk.expand(info, &mut okm)
        .expect("HKDF-SHA256 32-byte expand cannot fail");
    okm
}

/// Dẫn xuất khoá raw 256-bit dạng 64 ký tự hex cho SQLCipher của tài khoản `uid`.
pub fn derive_db_key_hex(master: &[u8; 32], uid: &str) -> String {
    let info = format!("db-v1:{}", uid.trim());
    let sub = derive_subkey(master, info.as_bytes());
    encode_hex(&sub)
}

/// Lấy khoá SQLCipher 64-hex hiện hành cho tài khoản `uid` từ OS Keyring (nếu khả dụng).
pub fn current_db_key_hex(uid: &str) -> Option<String> {
    let uid = uid.trim();
    if uid.is_empty() {
        return None;
    }
    let master = load_or_create_master_key()?;
    Some(derive_db_key_hex(&master, uid))
}

/// Mã hoá `{secret_key, cookies}` bằng AES-256-GCM (AAD = `uid`), trả về chuỗi base64 (`nonce || ct`).
pub fn encrypt_session_secrets(
    master: &[u8; 32],
    uid: &str,
    secret_key: &str,
    cookies: &str,
) -> Result<String, String> {
    let key_bytes = derive_subkey(master, b"session-v1");
    let cipher =
        Aes256Gcm::new_from_slice(&key_bytes).map_err(|e| format!("khởi tạo AES-GCM: {e}"))?;
    let nonce_bytes = random_bytes::<12>()?;
    let nonce = Nonce::from_slice(&nonce_bytes);
    let plain = serde_json::to_vec(&SessionSecretsPayload {
        secret_key: secret_key.to_string(),
        cookies: cookies.to_string(),
    })
    .map_err(|e| format!("mã hoá JSON phiên: {e}"))?;
    let ct = cipher
        .encrypt(
            nonce,
            Payload {
                msg: &plain,
                aad: uid.trim().as_bytes(),
            },
        )
        .map_err(|e| format!("mã hoá AES-GCM phiên: {e}"))?;
    let mut combined = Vec::with_capacity(12 + ct.len());
    combined.extend_from_slice(&nonce_bytes);
    combined.extend_from_slice(&ct);
    Ok(base64::engine::general_purpose::STANDARD.encode(combined))
}

/// Giải mã `encrypted_secrets` từ `session.json`, trả về `(secret_key, cookies)`.
pub fn decrypt_session_secrets(
    master: &[u8; 32],
    uid: &str,
    encoded: &str,
) -> Result<(String, String), String> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|e| format!("giải mã base64 phiên: {e}"))?;
    if raw.len() <= 12 {
        return Err("dữ liệu phiên mã hoá quá ngắn".to_string());
    }
    let (nonce_bytes, ct) = raw.split_at(12);
    let key_bytes = derive_subkey(master, b"session-v1");
    let cipher =
        Aes256Gcm::new_from_slice(&key_bytes).map_err(|e| format!("khởi tạo AES-GCM: {e}"))?;
    let plain = cipher
        .decrypt(
            Nonce::from_slice(nonce_bytes),
            Payload {
                msg: ct,
                aad: uid.trim().as_bytes(),
            },
        )
        .map_err(|_| "không giải mã được phiên (khoá Keyring không khớp hoặc tệp bị sửa)".to_string())?;
    let parsed: SessionSecretsPayload =
        serde_json::from_slice(&plain).map_err(|e| format!("JSON phiên giải mã lỗi: {e}"))?;
    Ok((parsed.secret_key, parsed.cookies))
}

fn argon2id_engine() -> Argon2<'static> {
    // Thông số chuẩn OWASP: Argon2id v1.3, m = 19 MiB, t = 2, p = 1, output = 32 bytes.
    let params = Params::new(19_456, 2, 1, Some(32)).expect("Argon2id params hợp lệ");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// Băm mật mã ẩn hội thoại bằng Argon2id + salt CSPRNG 16 byte. Trả `(salt_hex, "argon2id$<hash_hex>")`.
pub fn hash_pin_argon2id(pin: &str) -> Result<(String, String), String> {
    let salt_bytes = random_bytes::<16>()?;
    let salt_hex = encode_hex(&salt_bytes);
    let mut out = [0u8; 32];
    argon2id_engine()
        .hash_password_into(pin.trim().as_bytes(), &salt_bytes, &mut out)
        .map_err(|e| format!("Argon2id hash lỗi: {e}"))?;
    Ok((salt_hex, format!("{ARGON2_PREFIX}{}", encode_hex(&out))))
}

/// Xác thực mật mã ẩn hội thoại. Trả `(matched, needs_upgrade_from_legacy_md5)`.
pub fn verify_pin_hash(salt: &str, stored_hash: &str, pin: &str) -> (bool, bool) {
    let pin = pin.trim();
    if let Some(expected_hex) = stored_hash.strip_prefix(ARGON2_PREFIX) {
        let Some(salt_bytes) = decode_hex(salt) else {
            return (false, false);
        };
        let Some(expected) = decode_hex(expected_hex) else {
            return (false, false);
        };
        if expected.len() != 32 {
            return (false, false);
        }
        let mut out = [0u8; 32];
        if argon2id_engine()
            .hash_password_into(pin.as_bytes(), &salt_bytes, &mut out)
            .is_err()
        {
            return (false, false);
        }
        (ct_eq(&out, &expected), false)
    } else {
        // Tương thích ngược PIN băm MD5 ở phiên bản cũ; nếu khớp báo caller tự nâng cấp lên Argon2id.
        let given = format!("{:x}", md5::compute(format!("{salt}{pin}").as_bytes()));
        let matched = ct_eq(given.as_bytes(), stored_hash.as_bytes());
        (matched, matched)
    }
}

/// Siết quyền tệp đơn lẻ về `0600` trên Unix (không tác dụng trên Windows vì đã có NTFS ACL theo user).
pub fn set_file_mode_0600(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(md) = std::fs::metadata(path) {
            if md.is_file() {
                let mut p = md.permissions();
                if p.mode() & 0o777 != 0o600 {
                    p.set_mode(0o600);
                    let _ = std::fs::set_permissions(path, p);
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Siết quyền thư mục về `0700` trên Unix.
pub fn set_dir_mode_0700(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(md) = std::fs::metadata(path) {
            if md.is_dir() {
                let mut p = md.permissions();
                if p.mode() & 0o777 != 0o700 {
                    p.set_mode(0o700);
                    let _ = std::fs::set_permissions(path, p);
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Siết quyền thư mục dữ liệu gốc, thư mục con, tệp log và xoá tệp cookie dạng rõ từ bản cũ nếu còn trên đĩa.
pub fn harden_data_dir(data_dir: &Path) {
    set_dir_mode_0700(data_dir);
    for sub in ["accounts", "thumbs", "rich-cache", "downloads", "paste", "profiles", "runtime"] {
        set_dir_mode_0700(&data_dir.join(sub));
    }
    for fname in [
        "session.json",
        "app.log",
        "app.log.old",
        "call.log",
        "call.log.1",
        "group.log",
        "sync.log",
        "zalo-lite.db",
        "zalo-lite.db-wal",
        "zalo-lite.db-shm",
    ] {
        set_file_mode_0600(&data_dir.join(fname));
    }
    // Xoá tệp cookie dạng rõ tồn đọng từ các bản cài cũ nếu còn trên đĩa.
    let legacy_cookies = data_dir.join("webview-session-cookies.txt");
    if legacy_cookies.exists() {
        let _ = std::fs::remove_file(&legacy_cookies);
    }
    // Siết quyền từng thư mục tài khoản `accounts/<uid>` + `sync.log` + `zalo-lite.db*`.
    if let Ok(entries) = std::fs::read_dir(data_dir.join("accounts")) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                set_dir_mode_0700(&p);
                for sub in ["files", "thumbs"] {
                    set_dir_mode_0700(&p.join(sub));
                }
                for f in ["sync.log", "zalo-lite.db", "zalo-lite.db-wal", "zalo-lite.db-shm"] {
                    set_file_mode_0600(&p.join(f));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hkdf_derives_distinct_keys_per_uid_and_purpose() {
        let mk = [0x42u8; 32];
        let k_sess = encode_hex(&derive_subkey(&mk, b"session-v1"));
        let k_db1 = derive_db_key_hex(&mk, "1638179590741156401");
        let k_db2 = derive_db_key_hex(&mk, "636073905705159727");
        assert_eq!(k_db1.len(), 64);
        assert_eq!(k_db2.len(), 64);
        assert_ne!(k_sess, k_db1);
        assert_ne!(k_db1, k_db2);
        // Deterministic cho cùng master + uid.
        assert_eq!(k_db1, derive_db_key_hex(&mk, "1638179590741156401"));
    }

    #[test]
    fn session_secrets_aes_gcm_roundtrip_and_aad_tamper_rejected() {
        let mk = [0x99u8; 32];
        let uid = "1638179590741156401";
        let enc = encrypt_session_secrets(&mk, uid, "zpw-secret-xyz", "zpw_sek=abc; zpw_type=30")
            .expect("encrypt ok");
        assert!(!enc.contains("zpw-secret-xyz"));
        assert!(!enc.contains("zpw_sek"));
        let (sk, ck) = decrypt_session_secrets(&mk, uid, &enc).expect("decrypt ok");
        assert_eq!(sk, "zpw-secret-xyz");
        assert_eq!(ck, "zpw_sek=abc; zpw_type=30");
        // Đổi uid (AAD sai) -> phải từ chối giải mã.
        assert!(decrypt_session_secrets(&mk, "999999999", &enc).is_err());
        // Đổi master key -> phải từ chối giải mã.
        assert!(decrypt_session_secrets(&[0x11u8; 32], uid, &enc).is_err());
    }

    #[test]
    fn pin_argon2id_roundtrip_and_legacy_md5_upgrade_detected() {
        let (salt, hash) = hash_pin_argon2id("2468").expect("argon2id ok");
        assert!(hash.starts_with(ARGON2_PREFIX));
        assert_eq!(verify_pin_hash(&salt, &hash, "2468"), (true, false));
        assert_eq!(verify_pin_hash(&salt, &hash, "1234"), (false, false));

        // Kiểm tra tương thích ngược MD5 cũ + cờ tự nâng cấp.
        let old_salt = "deadbeef";
        let old_hash = format!("{:x}", md5::compute(format!("{old_salt}9876").as_bytes()));
        assert_eq!(verify_pin_hash(old_salt, &old_hash, "9876"), (true, true));
        assert_eq!(verify_pin_hash(old_salt, &old_hash, "0000"), (false, false));
    }

    #[test]
    fn master_key_corrupt_hex_or_keyring_error_never_overwrites_existing_entry() {
        // 1) Hex hỏng định dạng -> trả Err và TUYỆT ĐỐI không gọi write_entry.
        let mut overwritten = false;
        let res_corrupt = load_or_create_master_key_with(
            || Ok(Some("not-valid-hex-zzzz".to_string())),
            |_| {
                overwritten = true;
                Ok(())
            },
        );
        assert!(res_corrupt.is_err(), "corrupt hex must fail closed");
        assert!(!overwritten, "must never overwrite existing keyring entry on corrupt hex");

        // 2) Hex sai độ dài (16 byte thay vì 32 byte) -> trả Err và không ghi đè.
        let mut overwritten_short = false;
        let res_short = load_or_create_master_key_with(
            || Ok(Some("00112233445566778899aabbccddeeff".to_string())),
            |_| {
                overwritten_short = true;
                Ok(())
            },
        );
        assert!(res_short.is_err());
        assert!(!overwritten_short);

        // 3) Keyring đang khoá / lỗi truy cập -> trả Err và không ghi đè.
        let mut overwritten_locked = false;
        let res_locked = load_or_create_master_key_with(
            || Err("Secret Service collection is locked".to_string()),
            |_| {
                overwritten_locked = true;
                Ok(())
            },
        );
        assert!(res_locked.is_err());
        assert!(!overwritten_locked);

        // 4) Chỉ khi NoEntry (`Ok(None)`) mới sinh khoá mới 32B (64 hex) và lưu vào Keyring.
        let mut saved_hex = String::new();
        let created = load_or_create_master_key_with(
            || Ok(None),
            |hex| {
                saved_hex = hex.to_string();
                Ok(())
            },
        )
        .expect("NoEntry should create fresh 32B master key");
        assert_eq!(saved_hex.len(), 64);
        assert_eq!(encode_hex(&created), saved_hex);

        // 5) Đọc lại đúng 64-hex đã lưu -> khớp khóa và không ghi lại.
        let mut rewrote = false;
        let loaded = load_or_create_master_key_with(
            || Ok(Some(saved_hex.clone())),
            |_| {
                rewrote = true;
                Ok(())
            },
        )
        .expect("valid 64-hex should load");
        assert_eq!(loaded, created);
        assert!(!rewrote);
    }

    #[test]
    fn keyring_namespace_is_isolated_per_profile_and_preserves_default() {
        assert_eq!(keyring_service_for_profile("default"), "me.zalo.lite.unofficial");
        assert_eq!(master_key_user_for_profile("default"), "master_key_v1");

        assert_eq!(
            keyring_service_for_profile("profile-2"),
            "me.zalo.lite.unofficial.profile.profile-2"
        );
        assert_eq!(master_key_user_for_profile("profile-2"), "master_key_v1.profile-2");

        assert_ne!(
            keyring_service_for_profile("profile-2"),
            keyring_service_for_profile("profile-3")
        );
        assert_ne!(
            master_key_user_for_profile("profile-2"),
            master_key_user_for_profile("profile-3")
        );
    }
}
