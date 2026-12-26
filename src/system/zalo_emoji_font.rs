//! Tổng hợp bộ font màu OpenType `sbix` (`family = "Zalo Emoji"`) thuần Rust từ chính
//! `emoji-sprite.png` + `emoji-map.json` của Zalo và nạp vào `GPUI TextSystem`.
//!
//! Nhờ đó mọi ô nhập văn bản thuần GPUI (`composer` gõ `:D`, `:)`, `:))`, `/-heart`…,
//! hộp tìm kiếm, text selectable…) đều hiển thị **100% đúng bộ emoji Zalo** thay vì
//! rơi sang font emoji ngoài (`Segoe UI Emoji` / `Noto Color Emoji`).
//!
//! File font được cache tại `<data_dir>/thumbs/zalo-emoji-v2.ttf` (~2–3 MB):
//! - Lần đầu: cắt từ `emoji-sprite.png` và đóng gói ~180–300ms (1 lần duy nhất).
//! - Các lần mở sau: đọc thẳng từ đĩa trong <5ms.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};

use image::imageops::FilterType;

use crate::api;

const FONT_CACHE_FILE: &str = "zalo-emoji-v5.ttf";
const LEGACY_FONT_CACHE_FILES: &[&str] = &[
    "zalo-emoji-v2.ttf",
    "zalo-emoji-v3.ttf",
    "zalo-emoji-v4.ttf",
];
const EMOJI_ADVANCE: u16 = 1120;
const EMOJI_LSB: i16 = 48;
const FAMILY_NAME: &str = "Zalo Emoji";
const SUBFAMILY_NAME: &str = "Regular";
const POSTSCRIPT_NAME: &str = "ZaloEmoji";
const UNITS_PER_EM: u16 = 1024;
const ASCENDER: i16 = 896;
const DESCENDER: i16 = -128;
const STRIKE_PPEM: u16 = 48;
/// Hạ nhẹ baseline để ô emoji 48×48 nằm cân giữa dòng chữ trong `Input`.
const SBIX_ORIGIN_Y: i16 = -6;

/// Lấy bytes font TTF `sbix` `"Zalo Emoji"` (đọc cache đĩa hoặc tổng hợp 1 lần từ sprite Zalo).
pub fn ensure_zalo_emoji_font_bytes() -> Option<Vec<u8>> {
    let cache_path = cache_font_path();
    if let Some(ref p) = cache_path {
        if let Ok(bytes) = std::fs::read(p) {
            if bytes.len() > 16_384 && bytes.starts_with(&[0x00, 0x01, 0x00, 0x00]) {
                return Some(bytes);
            }
        }
    }

    let (sprite_path, cols, rows, mappings) = api::zalo_emoji_font_source()?;
    let extra = api::zalo_emoji_extra_font_source();
    let mut sources = vec![SpriteFontSource {
        sprite_path: &sprite_path,
        cols,
        rows,
        mappings: &mappings,
    }];
    if let Some((ref ex_path, ex_cols, ex_rows, ref ex_map)) = extra {
        sources.push(SpriteFontSource {
            sprite_path: ex_path,
            cols: ex_cols,
            rows: ex_rows,
            mappings: ex_map,
        });
    }
    let bytes = build_sbix_ttf_multi(&sources)?;
    if let Some(ref p) = cache_path {
        write_atomic(p, &bytes);
        if let Some(dir) = p.parent() {
            for old in LEGACY_FONT_CACHE_FILES {
                let _ = std::fs::remove_file(dir.join(old));
            }
        }
    }
    Some(bytes)
}

/// Register the cached `Zalo Emoji` font with macOS CoreText at process scope so
/// `kCTFontCascadeListAttribute` resolves it for fallback runs alongside `.AppleSystemUIFont`.
#[cfg(target_os = "macos")]
pub fn register_macos_process_font() -> bool {
    let Some(path) = cache_font_path() else {
        return false;
    };
    if !path.is_file() {
        return false;
    }
    register_macos_font_file(&path)
}

#[cfg(target_os = "macos")]
fn register_macos_font_file(path: &Path) -> bool {
    use std::ffi::c_void;
    use std::os::unix::ffi::OsStrExt as _;
    use std::sync::OnceLock;

    static REGISTERED: OnceLock<bool> = OnceLock::new();
    *REGISTERED.get_or_init(|| {
        #[link(name = "CoreFoundation", kind = "framework")]
        extern "C" {
            fn CFURLCreateFromFileSystemRepresentation(
                allocator: *const c_void,
                buffer: *const u8,
                buf_len: isize,
                is_directory: u8,
            ) -> *const c_void;
            fn CFRelease(cf: *const c_void);
        }
        #[link(name = "CoreText", kind = "framework")]
        extern "C" {
            fn CTFontManagerRegisterFontsForURL(
                font_url: *const c_void,
                scope: u32,
                error: *mut *const c_void,
            ) -> u8;
        }
        const K_CT_FONT_MANAGER_SCOPE_PROCESS: u32 = 1;
        let bytes = path.as_os_str().as_bytes();
        if bytes.is_empty() {
            return false;
        }
        unsafe {
            let url = CFURLCreateFromFileSystemRepresentation(
                std::ptr::null(),
                bytes.as_ptr(),
                bytes.len() as isize,
                0,
            );
            if url.is_null() {
                return false;
            }
            let mut err: *const c_void = std::ptr::null();
            let ok =
                CTFontManagerRegisterFontsForURL(url, K_CT_FONT_MANAGER_SCOPE_PROCESS, &mut err);
            if !err.is_null() {
                CFRelease(err);
            }
            CFRelease(url);
            ok != 0
        }
    })
}

fn cache_font_path() -> Option<PathBuf> {
    api::thumbs_dir().map(|d| d.join(FONT_CACHE_FILE))
}

fn write_atomic(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("ttf.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

pub struct SpriteFontSource<'a> {
    pub sprite_path: &'a Path,
    pub cols: u32,
    pub rows: u32,
    pub mappings: &'a [(u32, u32, u32)],
}

/// Đóng gói bộ font TrueType/OpenType có bảng màu `sbix` từ 1 ảnh sprite + danh sách
/// `(codepoint_u32, col, row)` đã sắp tăng dần theo codepoint.
pub fn build_sbix_ttf(
    sprite_path: &Path,
    cols: u32,
    rows: u32,
    mappings: &[(u32, u32, u32)],
) -> Option<Vec<u8>> {
    build_sbix_ttf_multi(&[SpriteFontSource {
        sprite_path,
        cols,
        rows,
        mappings,
    }])
}

/// Đóng gói bộ font màu `sbix` từ nhiều sprite sheet theo thứ tự ưu tiên (ví dụ sprite Zalo gốc
/// trước, rồi sprite Google Noto bổ sung Unicode 9.0–15.1 để phủ các codepoint còn thiếu mà
/// không bao giờ ghi đè emoji bản địa Zalo).
pub fn build_sbix_ttf_multi(sources: &[SpriteFontSource<'_>]) -> Option<Vec<u8>> {
    if sources.is_empty() {
        return None;
    }

    // Glyph 0 = `.notdef` (trống).
    // Glyph 1 = ô dự phòng trống ánh xạ cho `'m'` (`U+006D`): `gpui_wgpu::CosmicTextSystem::load_family`
    // kiểm tra `charmap().map('m') != 0` trước khi nhận một font vào `user_fallback_chain`.
    // Vì font chính ("Segoe UI") luôn có sẵn chữ `'m'`, GPUI không bao giờ rơi sang `"Zalo Emoji"`
    // cho chữ Latinh mà chỉ dùng `"Zalo Emoji"` cho toàn bộ ký tự emoji (`gid = 2..=N+1`).
    let mut glyph_pngs: Vec<Vec<u8>> = Vec::new();
    let mut cp_to_gid: Vec<(u32, u16)> = Vec::new();
    let mut seen_cps: HashSet<u32> = HashSet::new();
    cp_to_gid.push(('m' as u32, 1));
    seen_cps.insert('m' as u32);

    'sources: for src in sources {
        if src.cols == 0 || src.rows == 0 || src.mappings.is_empty() {
            continue;
        }
        let Ok(raw) = std::fs::read(src.sprite_path) else {
            continue;
        };
        let Ok(sheet) = image::load_from_memory(&raw) else {
            continue;
        };
        let cw = sheet.width() / src.cols;
        let ch = sheet.height() / src.rows;
        if cw == 0 || ch == 0 {
            continue;
        }
        let mut cell_to_gid: HashMap<(u32, u32), u16> = HashMap::new();
        for &(cp, col, row) in src.mappings {
            if col >= src.cols
                || row >= src.rows
                || cp == 0
                || cp > 0x10_FFFF
                || !seen_cps.insert(cp)
            {
                continue;
            }
            let gid = if let Some(&existing) = cell_to_gid.get(&(col, row)) {
                existing
            } else {
                if glyph_pngs.len() >= 65_000 {
                    break 'sources;
                }
                let sub = sheet.crop_imm(col * cw, row * ch, cw, ch);
                let scaled = if cw != STRIKE_PPEM as u32 || ch != STRIKE_PPEM as u32 {
                    sub.resize_exact(
                        STRIKE_PPEM as u32,
                        STRIKE_PPEM as u32,
                        FilterType::Triangle,
                    )
                } else {
                    sub
                };
                let mut buf = Cursor::new(Vec::new());
                if scaled.write_to(&mut buf, image::ImageFormat::Png).is_err() {
                    continue;
                }
                let next_gid = (glyph_pngs.len() + 2) as u16;
                glyph_pngs.push(buf.into_inner());
                cell_to_gid.insert((col, row), next_gid);
                next_gid
            };
            cp_to_gid.push((cp, gid));
        }
    }

    if glyph_pngs.is_empty() || cp_to_gid.len() <= 1 {
        return None;
    }
    cp_to_gid.sort_unstable_by_key(|&(cp, _)| cp);
    cp_to_gid.dedup_by_key(|x| x.0);

    let num_glyphs = (glyph_pngs.len() + 2) as u16;

    let head = build_head();
    let hhea = build_hhea(num_glyphs);
    let maxp = build_maxp(num_glyphs);
    let os2 = build_os2();
    let hmtx = build_hmtx(num_glyphs);
    let name = build_name();
    let post = build_post();
    let cmap = build_cmap(&cp_to_gid);
    let (glyf, loca) = build_glyf_and_loca(num_glyphs);
    let sbix = build_sbix(num_glyphs, &glyph_pngs);

    // Các bảng SFNT bắt buộc xếp theo thứ tự tag tăng dần (ASCII).
    let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"OS/2", os2),
        (*b"cmap", cmap),
        (*b"glyf", glyf),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"name", name),
        (*b"post", post),
        (*b"sbix", sbix),
    ];
    tables.sort_by_key(|(tag, _)| *tag);

    Some(assemble_sfnt(&tables))
}

fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn push_i16(out: &mut Vec<u8>, v: i16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn build_head() -> Vec<u8> {
    let mut b = Vec::with_capacity(54);
    push_u32(&mut b, 0x0001_0000); // major=1, minor=0
    push_u32(&mut b, 0x0001_0000); // fontRevision 1.0
    push_u32(&mut b, 0); // checkSumAdjustment (sẽ điền ở assemble_sfnt)
    push_u32(&mut b, 0x5F0F_3CF5); // magicNumber
    push_u16(&mut b, 0x000B); // flags
    push_u16(&mut b, UNITS_PER_EM);
    b.extend_from_slice(&0i64.to_be_bytes()); // created
    b.extend_from_slice(&0i64.to_be_bytes()); // modified
    push_i16(&mut b, 0); // xMin
    push_i16(&mut b, DESCENDER); // yMin
    push_i16(&mut b, EMOJI_LSB + UNITS_PER_EM as i16); // xMax
    push_i16(&mut b, ASCENDER); // yMax
    push_u16(&mut b, 0); // macStyle
    push_u16(&mut b, 8); // lowestRecPPEM
    push_i16(&mut b, 2); // fontDirectionHint
    push_i16(&mut b, 1); // indexToLocFormat = 1 (32-bit offsets)
    push_i16(&mut b, 0); // glyphDataFormat
    b
}

fn build_hhea(num_glyphs: u16) -> Vec<u8> {
    let mut b = Vec::with_capacity(36);
    push_u32(&mut b, 0x0001_0000); // version 1.0
    push_i16(&mut b, ASCENDER);
    push_i16(&mut b, DESCENDER);
    push_i16(&mut b, 0); // lineGap
    push_u16(&mut b, EMOJI_ADVANCE); // advanceWidthMax
    push_i16(&mut b, 0); // minLeftSideBearing
    push_i16(&mut b, EMOJI_ADVANCE as i16 - (EMOJI_LSB + UNITS_PER_EM as i16)); // minRightSideBearing
    push_i16(&mut b, EMOJI_LSB + UNITS_PER_EM as i16); // xMaxExtent
    push_i16(&mut b, 1); // caretSlopeRise
    push_i16(&mut b, 0); // caretSlopeRun
    push_i16(&mut b, 0); // caretOffset
    for _ in 0..4 {
        push_i16(&mut b, 0); // reserved
    }
    push_i16(&mut b, 0); // metricDataFormat
    push_u16(&mut b, num_glyphs); // numberOfHMetrics
    b
}

fn build_maxp(num_glyphs: u16) -> Vec<u8> {
    let mut b = Vec::with_capacity(32);
    push_u32(&mut b, 0x0001_0000); // TrueType maxp v1.0
    push_u16(&mut b, num_glyphs);
    push_u16(&mut b, 2); // maxPoints (2-point bounding box contours for sbix glyphs)
    push_u16(&mut b, 2); // maxContours
    push_u16(&mut b, 0); // maxCompositePoints
    push_u16(&mut b, 0); // maxCompositeContours
    push_u16(&mut b, 2); // maxZones
    for _ in 0..8 {
        push_u16(&mut b, 0);
    }
    b
}

/// Build `glyf` + 32-bit `loca` where each emoji glyph carries two zero-area 1-point contours
/// spanning `[EMOJI_LSB, DESCENDER]..[EMOJI_LSB + UNITS_PER_EM, ASCENDER]` so CoreText
/// `CTFontGetBoundingRectsForGlyphs` reports real glyph bounds without drawing outline ink.
fn build_glyf_and_loca(num_glyphs: u16) -> (Vec<u8>, Vec<u8>) {
    let x_min = EMOJI_LSB;
    let y_min = DESCENDER;
    let x_max = EMOJI_LSB + UNITS_PER_EM as i16;
    let y_max = ASCENDER;
    let dx = x_max - x_min;
    let dy = y_max - y_min;

    let mut record = Vec::with_capacity(28);
    push_i16(&mut record, 2); // numberOfContours
    push_i16(&mut record, x_min);
    push_i16(&mut record, y_min);
    push_i16(&mut record, x_max);
    push_i16(&mut record, y_max);
    push_u16(&mut record, 0); // endPtsOfContours[0]
    push_u16(&mut record, 1); // endPtsOfContours[1]
    push_u16(&mut record, 0); // instructionLength
    record.push(0x01); // flags[0]: ON_CURVE, 16-bit deltas
    record.push(0x01); // flags[1]: ON_CURVE, 16-bit deltas
    push_i16(&mut record, x_min);
    push_i16(&mut record, dx);
    push_i16(&mut record, y_min);
    push_i16(&mut record, dy);
    while record.len() % 4 != 0 {
        record.push(0);
    }

    let emoji_count = num_glyphs.saturating_sub(2) as usize;
    let mut glyf = Vec::with_capacity(emoji_count * record.len() + 4);
    let mut loca = Vec::with_capacity((num_glyphs as usize + 1) * 4);

    // Glyph 0 (`.notdef`) and Glyph 1 (`'m'` gate) remain empty outlines.
    push_u32(&mut loca, 0);
    for gid in 0..num_glyphs {
        if gid >= 2 {
            glyf.extend_from_slice(&record);
        }
        push_u32(&mut loca, glyf.len() as u32);
    }
    if glyf.is_empty() {
        glyf.resize(4, 0);
    }
    (glyf, loca)
}

fn build_os2() -> Vec<u8> {
    let mut b = Vec::with_capacity(96);
    push_u16(&mut b, 4); // version 4
    push_i16(&mut b, UNITS_PER_EM as i16); // xAvgCharWidth
    push_u16(&mut b, 400); // usWeightClass = Normal
    push_u16(&mut b, 5); // usWidthClass = Medium
    push_u16(&mut b, 0); // fsType
    push_i16(&mut b, 512); // ySubscriptXSize
    push_i16(&mut b, 512); // ySubscriptYSize
    push_i16(&mut b, 0);
    push_i16(&mut b, 128);
    push_i16(&mut b, 512); // ySuperscriptXSize
    push_i16(&mut b, 512);
    push_i16(&mut b, 0);
    push_i16(&mut b, 384);
    push_i16(&mut b, 50); // yStrikeoutSize
    push_i16(&mut b, 300); // yStrikeoutPosition
    push_i16(&mut b, 0); // sFamilyClass
    b.extend_from_slice(&[0u8; 10]); // panose
    push_u32(&mut b, 0); // ulUnicodeRange1
    push_u32(&mut b, 0x0200_0000); // ulUnicodeRange2 (non-BMP / emoticons bit)
    push_u32(&mut b, 0);
    push_u32(&mut b, 0);
    b.extend_from_slice(b"ZALX"); // achVendID
    push_u16(&mut b, 0x0040); // fsSelection = REGULAR
    push_u16(&mut b, 0x0020); // usFirstCharIndex
    push_u16(&mut b, 0xFFFF); // usLastCharIndex
    push_i16(&mut b, ASCENDER); // sTypoAscender
    push_i16(&mut b, DESCENDER); // sTypoDescender
    push_i16(&mut b, 0); // sTypoLineGap
    push_u16(&mut b, ASCENDER as u16); // usWinAscent
    push_u16(&mut b, (-DESCENDER) as u16); // usWinDescent
    push_u32(&mut b, 1); // ulCodePageRange1
    push_u32(&mut b, 0); // ulCodePageRange2
    push_i16(&mut b, 512); // sxHeight
    push_i16(&mut b, 768); // sCapHeight
    push_u16(&mut b, 0); // usDefaultChar
    push_u16(&mut b, 0x0020); // usBreakChar
    push_u16(&mut b, 1); // usMaxContext
    b
}

fn build_hmtx(num_glyphs: u16) -> Vec<u8> {
    let mut b = Vec::with_capacity(num_glyphs as usize * 4);
    for gid in 0..num_glyphs {
        // Glyph 0 (`.notdef`) & Glyph 1 (`'m'` gate): 512; mọi emoji (`gid >= 2`): 1120 (~1.10em).
        let adv = if gid <= 1 { 512 } else { EMOJI_ADVANCE };
        let lsb = if gid <= 1 { 0 } else { EMOJI_LSB };
        push_u16(&mut b, adv);
        push_i16(&mut b, lsb);
    }
    b
}

fn build_name() -> Vec<u8> {
    let entries: &[(u16, &str)] = &[
        (1, FAMILY_NAME),
        (2, SUBFAMILY_NAME),
        (3, "Zalux:ZaloEmoji:2.0"),
        (4, FAMILY_NAME),
        (5, "Version 2.0"),
        (6, POSTSCRIPT_NAME),
        (16, FAMILY_NAME),
        (17, SUBFAMILY_NAME),
    ];

    let mut records: Vec<(u16, u16, u16, u16, Vec<u8>)> = Vec::new();
    for &(name_id, text) in entries {
        let utf16: Vec<u8> = text
            .encode_utf16()
            .flat_map(|u| u.to_be_bytes())
            .collect();
        // Platform 0 (Unicode), Encoding 3, Lang 0
        records.push((0, 3, 0, name_id, utf16.clone()));
        // Platform 3 (Windows), Encoding 1 (BMP), Lang 0x0409 (en-US)
        records.push((3, 1, 0x0409, name_id, utf16));
    }
    records.sort_by_key(|r| (r.0, r.1, r.2, r.3));

    let count = records.len() as u16;
    let string_offset = 6u16 + count * 12;
    let mut b = Vec::new();
    push_u16(&mut b, 0); // format 0
    push_u16(&mut b, count);
    push_u16(&mut b, string_offset);

    let mut storage = Vec::new();
    for (plat, enc, lang, nid, data) in records {
        let off = storage.len() as u16;
        let len = data.len() as u16;
        storage.extend_from_slice(&data);
        push_u16(&mut b, plat);
        push_u16(&mut b, enc);
        push_u16(&mut b, lang);
        push_u16(&mut b, nid);
        push_u16(&mut b, len);
        push_u16(&mut b, off);
    }
    b.extend_from_slice(&storage);
    b
}

fn build_post() -> Vec<u8> {
    let mut b = Vec::with_capacity(32);
    push_u32(&mut b, 0x0003_0000); // format 3.0 (không lưu tên glyph)
    push_u32(&mut b, 0); // italicAngle
    push_i16(&mut b, -100); // underlinePosition
    push_i16(&mut b, 50); // underlineThickness
    push_u32(&mut b, 0); // isFixedPitch
    push_u32(&mut b, 0);
    push_u32(&mut b, 0);
    push_u32(&mut b, 0);
    push_u32(&mut b, 0);
    b
}

fn build_cmap(cp_to_gid: &[(u32, u16)]) -> Vec<u8> {
    // Gom nhóm liên tiếp `(startCharCode, endCharCode, startGlyphID)` cho Format 12.
    let mut groups: Vec<(u32, u32, u32)> = Vec::new();
    for &(cp, gid) in cp_to_gid {
        let gid32 = gid as u32;
        if let Some(last) = groups.last_mut() {
            if cp == last.1 + 1 && gid32 == last.2 + (last.1 - last.0) + 1 {
                last.1 = cp;
                continue;
            }
        }
        groups.push((cp, cp, gid32));
    }

    let mut fmt12 = Vec::with_capacity(16 + groups.len() * 12);
    push_u16(&mut fmt12, 12); // format
    push_u16(&mut fmt12, 0); // reserved
    push_u32(&mut fmt12, (16 + groups.len() * 12) as u32); // length
    push_u32(&mut fmt12, 0); // language
    push_u32(&mut fmt12, groups.len() as u32); // numGroups
    for (s, e, g) in groups {
        push_u32(&mut fmt12, s);
        push_u32(&mut fmt12, e);
        push_u32(&mut fmt12, g);
    }

    // Format 14 (UVS `U+FE0F` default mapping) để chuỗi như `❤️` (`U+2764 U+FE0F`) khớp trực tiếp.
    let mut uvs_ranges: Vec<(u32, u8)> = Vec::new();
    for &(cp, _) in cp_to_gid {
        if let Some(last) = uvs_ranges.last_mut() {
            let end = last.0 + last.1 as u32;
            if cp == end + 1 && last.1 < 255 {
                last.1 += 1;
                continue;
            }
        }
        uvs_ranges.push((cp, 0));
    }
    let default_uvs_off = 10u32 + 11u32; // header(10) + 1 varSelectorRecord(11)
    let default_uvs_len = 4 + uvs_ranges.len() * 4;
    let mut fmt14 = Vec::with_capacity(default_uvs_off as usize + default_uvs_len);
    push_u16(&mut fmt14, 14); // format
    push_u32(&mut fmt14, default_uvs_off + default_uvs_len as u32); // length
    push_u32(&mut fmt14, 1); // numVarSelectorRecords
    // varSelector = 0x00FE0F (24-bit big endian)
    fmt14.extend_from_slice(&[0x00, 0xFE, 0x0F]);
    push_u32(&mut fmt14, default_uvs_off);
    push_u32(&mut fmt14, 0); // nonDefaultUVSOffset = 0
    push_u32(&mut fmt14, uvs_ranges.len() as u32);
    for (start_cp, add_cnt) in uvs_ranges {
        fmt14.push(((start_cp >> 16) & 0xFF) as u8);
        fmt14.push(((start_cp >> 8) & 0xFF) as u8);
        fmt14.push((start_cp & 0xFF) as u8);
        fmt14.push(add_cnt);
    }

    // 3 encoding records: (0,4)->fmt12, (0,5)->fmt14, (3,10)->fmt12
    let fmt12_off = 4u32 + 3 * 8;
    let fmt14_off = fmt12_off + fmt12.len() as u32;
    let mut b = Vec::with_capacity(fmt14_off as usize + fmt14.len());
    push_u16(&mut b, 0); // version
    push_u16(&mut b, 3); // numTables
    // Record 1: Platform 0, Encoding 4 (Unicode Full)
    push_u16(&mut b, 0);
    push_u16(&mut b, 4);
    push_u32(&mut b, fmt12_off);
    // Record 2: Platform 0, Encoding 5 (Unicode Variation Sequences)
    push_u16(&mut b, 0);
    push_u16(&mut b, 5);
    push_u32(&mut b, fmt14_off);
    // Record 3: Platform 3, Encoding 10 (Windows Unicode Full)
    push_u16(&mut b, 3);
    push_u16(&mut b, 10);
    push_u32(&mut b, fmt12_off);

    b.extend_from_slice(&fmt12);
    b.extend_from_slice(&fmt14);
    b
}

fn build_sbix(num_glyphs: u16, glyph_pngs: &[Vec<u8>]) -> Vec<u8> {
    let mut strike = Vec::new();
    push_u16(&mut strike, STRIKE_PPEM);
    push_u16(&mut strike, 72); // ppi

    let offsets_len = (num_glyphs as usize + 1) * 4;
    let mut data_off = (4 + offsets_len) as u32;
    let mut offsets: Vec<u32> = Vec::with_capacity(num_glyphs as usize + 1);
    let mut payload = Vec::new();

    // Glyph 0 (`.notdef`) và Glyph 1 (`'m'` gate): dữ liệu `sbix` rỗng.
    offsets.push(data_off);
    offsets.push(data_off);
    for png in glyph_pngs {
        offsets.push(data_off);
        push_i16(&mut payload, 0); // originOffsetX
        push_i16(&mut payload, SBIX_ORIGIN_Y); // originOffsetY
        payload.extend_from_slice(b"png ");
        payload.extend_from_slice(png);
        data_off += (8 + png.len()) as u32;
    }
    offsets.push(data_off);

    for off in offsets {
        push_u32(&mut strike, off);
    }
    strike.extend_from_slice(&payload);

    let mut b = Vec::with_capacity(12 + strike.len());
    push_u16(&mut b, 1); // version
    push_u16(&mut b, 1); // flags (bit 0 = 1 theo spec sbix)
    push_u32(&mut b, 1); // numStrikes
    push_u32(&mut b, 12); // strikeOffsets[0]
    b.extend_from_slice(&strike);
    b
}

fn table_checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    let mut chunks = data.chunks_exact(4);
    for c in &mut chunks {
        sum = sum.wrapping_add(u32::from_be_bytes([c[0], c[1], c[2], c[3]]));
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut tail = [0u8; 4];
        tail[..rem.len()].copy_from_slice(rem);
        sum = sum.wrapping_add(u32::from_be_bytes(tail));
    }
    sum
}

fn assemble_sfnt(tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let num_tables = tables.len() as u16;
    let mut entry_selector = 0u16;
    let mut search_range = 16u16;
    while search_range * 2 <= num_tables * 16 {
        search_range *= 2;
        entry_selector += 1;
    }
    let range_shift = num_tables * 16 - search_range;

    let mut out = Vec::new();
    push_u32(&mut out, 0x0001_0000); // TrueType sfntVersion
    push_u16(&mut out, num_tables);
    push_u16(&mut out, search_range);
    push_u16(&mut out, entry_selector);
    push_u16(&mut out, range_shift);

    let mut offset = 12u32 + (num_tables as u32) * 16;
    let mut head_offset: Option<usize> = None;
    for (tag, data) in tables {
        let csum = table_checksum(data);
        let len = data.len() as u32;
        if tag == b"head" {
            head_offset = Some(offset as usize);
        }
        out.extend_from_slice(tag);
        push_u32(&mut out, csum);
        push_u32(&mut out, offset);
        push_u32(&mut out, len);
        offset += (len + 3) & !3;
    }

    for (_, data) in tables {
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }

    if let Some(hoff) = head_offset {
        let full_sum = table_checksum(&out);
        let adj = 0xB1B0_AFBAu32.wrapping_sub(full_sum);
        out[hoff + 8..hoff + 12].copy_from_slice(&adj.to_be_bytes());
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_sbix_ttf_with_zalo_smileys() {
        let (sprite_path, cols, rows, mappings) =
            api::zalo_emoji_font_source().expect("emoji sprite + map phải có sẵn trong repo");
        assert!(mappings.len() > 200, "phải ánh xạ hàng trăm emoji Zalo");
        // Kiểm tra các biểu cảm hay gõ nhanh `:D` (`😄`), `:)` (`🙂`), `:))` (`😂`), `/-heart` (`❤`)
        for cp in ['😄' as u32, '🙂' as u32, '😂' as u32, '❤' as u32] {
            assert!(
                mappings.iter().any(|&(c, _, _)| c == cp),
                "thiếu codepoint U+{cp:04X} trong font Zalo Emoji"
            );
        }
        let sample: Vec<(u32, u32, u32)> = mappings.into_iter().take(16).collect();
        let bytes = build_sbix_ttf(&sprite_path, cols, rows, &sample).expect("build sbix ttf");
        assert!(bytes.starts_with(&[0x00, 0x01, 0x00, 0x00]));
        assert!(bytes.windows(4).any(|w| w == b"sbix"));
        assert!(bytes.windows(4).any(|w| w == b"png "));
        assert!(bytes.windows(4).any(|w| w == b"cmap"));
        assert_eq!(table_checksum(&bytes), 0xB1B0_AFBA);
    }

    #[test]
    fn builds_multi_source_sbix_ttf_including_noto_unicode_14_and_15() {
        let (z_path, z_cols, z_rows, z_map) =
            api::zalo_emoji_font_source().expect("nguồn Zalo sprite");
        let (n_path, n_cols, n_rows, n_map) =
            api::zalo_emoji_extra_font_source().expect("nguồn Noto bổ sung");
        for cp in ['🥹' as u32, '🥺' as u32, '🤣' as u32, '🫶' as u32, '🩷' as u32] {
            assert!(
                n_map.iter().any(|&(c, _, _)| c == cp),
                "thiếu codepoint U+{cp:04X} trong nguồn Noto bổ sung"
            );
        }
        let z_sample: Vec<(u32, u32, u32)> = z_map.into_iter().take(8).collect();
        let n_sample: Vec<(u32, u32, u32)> = n_map
            .into_iter()
            .filter(|&(c, _, _)| matches!(c, 0x1F979 | 0x1F97A | 0x1F923 | 0x1FAF6 | 0x1FA77))
            .collect();
        let bytes = build_sbix_ttf_multi(&[
            SpriteFontSource {
                sprite_path: &z_path,
                cols: z_cols,
                rows: z_rows,
                mappings: &z_sample,
            },
            SpriteFontSource {
                sprite_path: &n_path,
                cols: n_cols,
                rows: n_rows,
                mappings: &n_sample,
            },
        ])
        .expect("build multi-source sbix ttf");
        assert!(bytes.starts_with(&[0x00, 0x01, 0x00, 0x00]));
        assert_eq!(table_checksum(&bytes), 0xB1B0_AFBA);
    }

    #[test]
    fn glyf_and_loca_provide_non_empty_bounds_for_emoji_glyphs() {
        let (glyf, loca) = build_glyf_and_loca(5);
        assert_eq!(loca.len(), 6 * 4);
        let off = |i: usize| u32::from_be_bytes(loca[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!(off(0), 0);
        assert_eq!(off(1), 0);
        assert_eq!(off(2), 0);
        assert_eq!(off(3), 28);
        assert_eq!(off(4), 56);
        assert_eq!(off(5), 84);
        assert_eq!(glyf.len(), 84);
        // Each emoji glyph starts with 2 contours and non-zero xMax/yMax bbox.
        assert_eq!(i16::from_be_bytes([glyf[0], glyf[1]]), 2);
        assert_eq!(i16::from_be_bytes([glyf[2], glyf[3]]), EMOJI_LSB);
        assert_eq!(i16::from_be_bytes([glyf[4], glyf[5]]), DESCENDER);
        assert_eq!(
            i16::from_be_bytes([glyf[6], glyf[7]]),
            EMOJI_LSB + UNITS_PER_EM as i16
        );
        assert_eq!(i16::from_be_bytes([glyf[8], glyf[9]]), ASCENDER);
    }
}
