//! Mã hoá và xác thực gói thoại/video SRTP cho giao thức ZRTC.
//!
//! - Master key + salt: 30 byte ASCII (16 + 14), lấy từ 30 ký tự đầu `session`/`sessId`.
//! - Cipher: AES-CM (AES-128-CTR).
//! - KDF: RFC 3711, IV = master_salt || 00 00, XOR label vào byte 1.
//! - Auth: HMAC-SHA1(auth_key, packet-không-tag || 00 00 00 00)[:10].

use aes::Aes128;
use ctr::cipher::{KeyIvInit, StreamCipher};
use hmac::{Hmac, Mac};
use sha1::Sha1;

use crate::error::{Result, ZaloApiError};

type Aes128Ctr = ctr::Ctr128BE<Aes128>;
type HmacSha1 = Hmac<Sha1>;

pub const SESSION_KEY_LEN: usize = 30;
pub const TAG_LEN: usize = 10;
pub const TAG_LEN_32: usize = 4;

const LABEL_ENC: u8 = 0x00;
const LABEL_AUTH: u8 = 0x01;
const LABEL_SALT: u8 = 0x02;

#[derive(Clone)]
pub struct SrtpKey {
    master_key: [u8; 16],
    master_salt: [u8; 14],
    enc_key: [u8; 16],
    auth_key: [u8; 20],
    salt: [u8; 14],
}

impl SrtpKey {
    /// `key` đúng 30 byte ASCII (16 master key + 14 salt).
    pub fn new(key: &[u8]) -> Result<Self> {
        if key.len() != SESSION_KEY_LEN {
            return Err(ZaloApiError::Crypto(format!(
                "srtp key phải 30 byte, nhận {}",
                key.len()
            )));
        }
        let mut master_key = [0u8; 16];
        let mut master_salt = [0u8; 14];
        master_key.copy_from_slice(&key[..16]);
        master_salt.copy_from_slice(&key[16..30]);

        let mut out = Self {
            master_key,
            master_salt,
            enc_key: [0; 16],
            auth_key: [0; 20],
            salt: [0; 14],
        };
        out.enc_key = out.kdf::<16>(LABEL_ENC);
        out.auth_key = out.kdf::<20>(LABEL_AUTH);
        out.salt = out.kdf::<14>(LABEL_SALT);
        Ok(out)
    }

    /// Lấy 30 ký tự đầu của `session`/`sessId` làm key.
    pub fn from_session_blob(session: &str) -> Result<Self> {
        let bytes = session.as_bytes();
        if bytes.len() < SESSION_KEY_LEN {
            return Err(ZaloApiError::Crypto("session blob quá ngắn".into()));
        }
        Self::new(&bytes[..SESSION_KEY_LEN])
    }

    /// Thử giải mã base64 từ `session` (hoặc tiền tố 40 ký tự đầu) để lấy 30 byte master key + salt.
    pub fn from_base64_blob(session: &str) -> Result<Self> {
        use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
        use base64::Engine as _;
        let t = session.trim();
        for slice in [t.get(..40).unwrap_or(t), t] {
            for decoded in [
                STANDARD.decode(slice),
                URL_SAFE.decode(slice),
                URL_SAFE_NO_PAD.decode(slice),
            ]
            .into_iter()
            .flatten()
            {
                if decoded.len() >= SESSION_KEY_LEN {
                    return Self::new(&decoded[..SESSION_KEY_LEN]);
                }
            }
        }
        Err(ZaloApiError::Crypto("session base64 không đủ 30 byte".into()))
    }

    fn kdf<const N: usize>(&self, label: u8) -> [u8; N] {
        let mut iv = [0u8; 16];
        iv[..14].copy_from_slice(&self.master_salt);
        // label << 48 trong số 112-bit = byte 7 của salt (14 byte).
        iv[7] ^= label;
        let mut out = [0u8; N];
        let mut c = Aes128Ctr::new(&self.master_key.into(), &iv.into());
        c.apply_keystream(&mut out);
        out
    }

    /// Độ dài RTP header (12 + CSRC + extension), None nếu packet không hợp lệ.
    pub fn rtp_header_len(pkt: &[u8]) -> Option<usize> {
        if pkt.len() < 12 || (pkt[0] >> 6) != 2 {
            return None;
        }
        let mut hl = 12 + 4 * (pkt[0] & 0x0f) as usize;
        if (pkt[0] & 0x10) != 0 {
            if pkt.len() < hl + 4 {
                return None;
            }
            let words = u16::from_be_bytes([pkt[hl + 2], pkt[hl + 3]]) as usize;
            hl += 4 + 4 * words;
        }
        if pkt.len() < hl {
            return None;
        }
        Some(hl)
    }

    fn packet_iv(&self, ssrc: u32, roc: u32, seq: u16) -> [u8; 16] {
        let mut salt16 = [0u8; 16];
        salt16[2..].copy_from_slice(&self.salt);
        let salt = u128::from_be_bytes(salt16);
        let index = ((roc as u128) << 16) | seq as u128;
        let iv = (salt << 16) ^ ((ssrc as u128) << 64) ^ (index << 16);
        iv.to_be_bytes()
    }

    fn tag(&self, packet_without_tag: &[u8], roc: u32) -> [u8; TAG_LEN] {
        let mut mac = HmacSha1::new_from_slice(&self.auth_key).expect("hmac key");
        mac.update(packet_without_tag);
        mac.update(&roc.to_be_bytes()); // RFC 3711 §4.2: append 4-byte ROC big-endian trước HMAC
        let out = mac.finalize().into_bytes();
        let mut tag = [0u8; TAG_LEN];
        tag.copy_from_slice(&out[..TAG_LEN]);
        tag
    }

    /// Mã hoá RTP packet → SRTP packet (thêm 10 byte tag).
    pub fn protect(&self, rtp: &[u8], roc: u32) -> Result<Vec<u8>> {
        let hl = Self::rtp_header_len(rtp)
            .ok_or_else(|| ZaloApiError::Crypto("rtp header không hợp lệ".into()))?;
        if rtp.len() < hl {
            return Err(ZaloApiError::Crypto("rtp packet quá ngắn".into()));
        }
        let seq = u16::from_be_bytes([rtp[2], rtp[3]]);
        let ssrc = u32::from_be_bytes([rtp[8], rtp[9], rtp[10], rtp[11]]);
        let iv = self.packet_iv(ssrc, roc, seq);

        let mut out = rtp.to_vec();
        {
            let payload = &mut out[hl..];
            let mut c = Aes128Ctr::new(&self.enc_key.into(), &iv.into());
            c.apply_keystream(payload);
        }
        let tag = self.tag(&out, roc);
        out.extend_from_slice(&tag);
        Ok(out)
    }

    /// Như `protect` nhưng KHÔNG thêm tag HMAC — policy `aes_cm_128_null_auth`
    /// (ZRTC dùng cho cuộc gọi nhóm: `createAndInitSRTP` chọn policy 3).
    pub fn protect_unauth(&self, rtp: &[u8], roc: u32) -> Result<Vec<u8>> {
        let hl = Self::rtp_header_len(rtp)
            .ok_or_else(|| ZaloApiError::Crypto("rtp header không hợp lệ".into()))?;
        if rtp.len() < hl {
            return Err(ZaloApiError::Crypto("rtp packet quá ngắn".into()));
        }
        let seq = u16::from_be_bytes([rtp[2], rtp[3]]);
        let ssrc = u32::from_be_bytes([rtp[8], rtp[9], rtp[10], rtp[11]]);
        let iv = self.packet_iv(ssrc, roc, seq);
        let mut out = rtp.to_vec();
        {
            let payload = &mut out[hl..];
            let mut c = Aes128Ctr::new(&self.enc_key.into(), &iv.into());
            c.apply_keystream(payload);
        }
        Ok(out)
    }

    /// Như `unprotect` nhưng không có tag HMAC (null auth).
    pub fn unprotect_unauth(&self, srtp: &[u8], roc: u32) -> Result<Vec<u8>> {
        let hl = Self::rtp_header_len(srtp)
            .ok_or_else(|| ZaloApiError::Crypto("srtp header không hợp lệ".into()))?;
        if srtp.len() < hl {
            return Err(ZaloApiError::Crypto("srtp packet quá ngắn".into()));
        }
        let seq = u16::from_be_bytes([srtp[2], srtp[3]]);
        let ssrc = u32::from_be_bytes([srtp[8], srtp[9], srtp[10], srtp[11]]);
        let iv = self.packet_iv(ssrc, roc, seq);
        let mut out = srtp.to_vec();
        {
            let payload = &mut out[hl..];
            let mut c = Aes128Ctr::new(&self.enc_key.into(), &iv.into());
            c.apply_keystream(payload);
        }
        Ok(out)
    }

    /// Giải mã SRTP packet → RTP packet. Trả lỗi nếu tag sai.
    pub fn unprotect(&self, srtp: &[u8], roc: u32) -> Result<Vec<u8>> {
        let hl = Self::rtp_header_len(srtp)
            .ok_or_else(|| ZaloApiError::Crypto("srtp header không hợp lệ".into()))?;
        if srtp.len() < hl + TAG_LEN {
            return Err(ZaloApiError::Crypto("srtp packet quá ngắn".into()));
        }
        let body_len = srtp.len() - TAG_LEN;
        let expected = self.tag(&srtp[..body_len], roc);
        if expected.as_slice() != &srtp[body_len..] {
            return Err(ZaloApiError::Crypto("srtp tag sai".into()));
        }
        let seq = u16::from_be_bytes([srtp[2], srtp[3]]);
        let ssrc = u32::from_be_bytes([srtp[8], srtp[9], srtp[10], srtp[11]]);
        let iv = self.packet_iv(ssrc, roc, seq);

        let mut out = srtp[..body_len].to_vec();
        {
            let payload = &mut out[hl..];
            let mut c = Aes128Ctr::new(&self.enc_key.into(), &iv.into());
            c.apply_keystream(payload);
        }
        Ok(out)
    }

    /// Mã hoá RTP packet → SRTP packet với tag HMAC-SHA1-32 (4 byte).
    pub fn protect_tag4(&self, rtp: &[u8], roc: u32) -> Result<Vec<u8>> {
        let hl = Self::rtp_header_len(rtp)
            .ok_or_else(|| ZaloApiError::Crypto("rtp header không hợp lệ".into()))?;
        if rtp.len() < hl {
            return Err(ZaloApiError::Crypto("rtp packet quá ngắn".into()));
        }
        let seq = u16::from_be_bytes([rtp[2], rtp[3]]);
        let ssrc = u32::from_be_bytes([rtp[8], rtp[9], rtp[10], rtp[11]]);
        let iv = self.packet_iv(ssrc, roc, seq);

        let mut out = rtp.to_vec();
        {
            let payload = &mut out[hl..];
            let mut c = Aes128Ctr::new(&self.enc_key.into(), &iv.into());
            c.apply_keystream(payload);
        }
        let tag = self.tag(&out, roc);
        out.extend_from_slice(&tag[..TAG_LEN_32]);
        Ok(out)
    }

    /// Giải mã SRTP packet với tag HMAC-SHA1-32 (4 byte).
    pub fn unprotect_tag4(&self, srtp: &[u8], roc: u32) -> Result<Vec<u8>> {
        let hl = Self::rtp_header_len(srtp)
            .ok_or_else(|| ZaloApiError::Crypto("srtp header không hợp lệ".into()))?;
        if srtp.len() < hl + TAG_LEN_32 {
            return Err(ZaloApiError::Crypto("srtp packet quá ngắn".into()));
        }
        let body_len = srtp.len() - TAG_LEN_32;
        let expected = self.tag(&srtp[..body_len], roc);
        if expected[..TAG_LEN_32] != srtp[body_len..] {
            return Err(ZaloApiError::Crypto("srtp tag32 sai".into()));
        }
        let seq = u16::from_be_bytes([srtp[2], srtp[3]]);
        let ssrc = u32::from_be_bytes([srtp[8], srtp[9], srtp[10], srtp[11]]);
        let iv = self.packet_iv(ssrc, roc, seq);

        let mut out = srtp[..body_len].to_vec();
        {
            let payload = &mut out[hl..];
            let mut c = Aes128Ctr::new(&self.enc_key.into(), &iv.into());
            c.apply_keystream(payload);
        }
        Ok(out)
    }

    /// IV của Zavi nhóm khi `srtpNoSeq = 1`: **bỏ `seq`** trong index
    /// (index = roc << 16). Keystream cố định trên cả ROC window — đã xác
    /// nên khối mã hoá đầu mỗi gói giữ cố định theo cửa sổ ROC
    /// (`...`) và decrypt → Annex-B `00 00 00 01` khớp frame engine decode.
    fn packet_iv_noseq(&self, ssrc: u32, roc: u32) -> [u8; 16] {
        let mut salt16 = [0u8; 16];
        salt16[2..].copy_from_slice(&self.salt);
        let salt = u128::from_be_bytes(salt16);
        let index = (roc as u128) << 16;
        let iv = (salt << 16) ^ ((ssrc as u128) << 64) ^ (index << 16);
        iv.to_be_bytes()
    }

    /// Như `unprotect` nhưng theo mode Zavi nhóm `srtpNoSeq`: IV bỏ `seq`
    /// và **không có tag HMAC** (null-auth). Đây là mode video cuộc gọi nhóm.
    pub fn unprotect_noseq(&self, srtp: &[u8], roc: u32) -> Result<Vec<u8>> {
        let hl = Self::rtp_header_len(srtp)
            .ok_or_else(|| ZaloApiError::Crypto("srtp header không hợp lệ".into()))?;
        if srtp.len() < hl {
            return Err(ZaloApiError::Crypto("srtp packet quá ngắn".into()));
        }
        let ssrc = u32::from_be_bytes([srtp[8], srtp[9], srtp[10], srtp[11]]);
        let iv = self.packet_iv_noseq(ssrc, roc);

        let mut out = srtp.to_vec();
        {
            let payload = &mut out[hl..];
            let mut c = Aes128Ctr::new(&self.enc_key.into(), &iv.into());
            c.apply_keystream(payload);
        }
        Ok(out)
    }

    /// Như `protect` nhưng mode Zavi nhóm `srtpNoSeq`: IV bỏ `seq`, không tag.
    pub fn protect_noseq(&self, rtp: &[u8], roc: u32) -> Result<Vec<u8>> {
        let hl = Self::rtp_header_len(rtp)
            .ok_or_else(|| ZaloApiError::Crypto("rtp header không hợp lệ".into()))?;
        if rtp.len() < hl {
            return Err(ZaloApiError::Crypto("rtp packet quá ngắn".into()));
        }
        let ssrc = u32::from_be_bytes([rtp[8], rtp[9], rtp[10], rtp[11]]);
        let iv = self.packet_iv_noseq(ssrc, roc);

        let mut out = rtp.to_vec();
        {
            let payload = &mut out[hl..];
            let mut c = Aes128Ctr::new(&self.enc_key.into(), &iv.into());
            c.apply_keystream(payload);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Vector kiểm thử đối chiếu chuẩn cho thuật toán dẫn xuất khoá & mã hoá SRTP.
    const KEY: &[u8] = b"0123456789abcdefghijklmnopqrst";
    const RTP_HEX: &str = "907000010000000011223344bede00015100010068656c6c6f2d6f7075732d7061796c6f6164";
    const PROTECTED_HEX: &str = "907000010000000011223344bede0001510001003ccabb7dfd448f10d504202fac33c6375092953ecefc13ccac39ec13";

    #[test]
    fn kdf_matches_vector() {
        let k = SrtpKey::new(KEY).unwrap();
        assert_eq!(hex::encode(k.enc_key), "c783957b095650efb316d543a3576cfa");
        assert_eq!(hex::encode(k.auth_key), "a4250f3c85fe6eec6ccb572dc456b50d250d594c");
        assert_eq!(hex::encode(k.salt), "b09e1335bbda82a3696548531def");
    }

    #[test]
    fn protect_matches_vector() {
        let k = SrtpKey::new(KEY).unwrap();
        let rtp = hex::decode(RTP_HEX).unwrap();
        let out = k.protect(&rtp, 0).unwrap();
        assert_eq!(hex::encode(&out), PROTECTED_HEX);
    }

    #[test]
    fn noseq_roundtrip() {
        let k = SrtpKey::new(KEY).unwrap();
        let rtp = hex::decode(RTP_HEX).unwrap();
        let out = k.protect_noseq(&rtp, 0).unwrap();
        let back = k.unprotect_noseq(&out, 0).unwrap();
        assert_eq!(back, rtp);
        // Không tag: độ dài không đổi.
        assert_eq!(out.len(), rtp.len());
    }

    #[test]
    fn noseq_iv_ignores_seq() {
        // `srtpNoSeq`: keystream cố định trong ROC — ciphertext đầu 2 packet
        // seq khác nhau phải giống nhau.
        let k = SrtpKey::new(KEY).unwrap();
        let mut a = hex::decode(RTP_HEX).unwrap();
        let mut b = a.clone();
        a[2..4].copy_from_slice(&10u16.to_be_bytes());
        b[2..4].copy_from_slice(&11u16.to_be_bytes());
        let ca = hex::encode(&k.protect_noseq(&a, 0).unwrap()[12..17]);
        let cb = hex::encode(&k.protect_noseq(&b, 0).unwrap()[12..17]);
        assert_eq!(ca, cb);
    }

    #[test]
    fn roundtrip_and_tamper() {
        let k = SrtpKey::new(KEY).unwrap();
        let rtp = hex::decode(RTP_HEX).unwrap();
        let srtp = k.protect(&rtp, 0).unwrap();
        assert_eq!(k.unprotect(&srtp, 0).unwrap(), rtp);

        let mut bad = srtp.clone();
        let n = bad.len();
        bad[n - 1] ^= 1;
        assert!(k.unprotect(&bad, 0).is_err());
    }

    #[test]
    fn session_blob_prefix_is_key() {
        let blob = "0123456789abcdefghijklmnopqrst".to_string() + "extra-data";
        let k = SrtpKey::from_session_blob(&blob).unwrap();
        assert_eq!(k.master_key, *b"0123456789abcdef");
        assert_eq!(k.master_salt, *b"ghijklmnopqrst");
    }

    #[test]
    fn hmac32_roundtrip_and_tamper() {
        let k = SrtpKey::new(KEY).unwrap();
        let rtp = hex::decode(RTP_HEX).unwrap();
        let srtp = k.protect_tag4(&rtp, 0).unwrap();
        assert_eq!(srtp.len(), rtp.len() + TAG_LEN_32);
        assert_eq!(k.unprotect_tag4(&srtp, 0).unwrap(), rtp);
        let mut bad = srtp.clone();
        *bad.last_mut().unwrap() ^= 0xff;
        assert!(k.unprotect_tag4(&bad, 0).is_err());
    }
}
