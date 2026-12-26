//! Zero-buffering real-time H.264 / HEVC / VP8 / VP9 packet decoder (`libavcodec` FFI).
//!
//! Loads system `libavcodec` / `libswscale` dynamically at runtime, feeding Annex-B access units directly into
//! `avcodec_send_packet` + `avcodec_receive_frame` with `flags=+low_delay` and
//! `threads=1`. Every complete IDR / P-frame produces an RGBA buffer in ~0.3–1.5 ms
//! with strictly zero `libavformat` demuxer / `probesize` buffering.

use std::ffi::{c_char, c_int, c_void, CString};
use std::io::{self, Read, Write};
use std::ptr;
use std::sync::OnceLock;

const AV_INPUT_BUFFER_PADDING_SIZE: usize = 64;
const SWS_BILINEAR: c_int = 2;
const SWS_BICUBIC: c_int = 4;
const AV_LOG_ERROR: c_int = 16;
const SWS_ROW_ALIGN: usize = 64;
const SWS_TAIL_PADDING: usize = 256;

#[repr(C)]
struct AVFramePrefix {
    data: [*mut u8; 8],
    linesize: [c_int; 8],
    extended_data: *mut *mut u8,
    width: c_int,
    height: c_int,
    nb_samples: c_int,
    format: c_int,
}

type FnAvcodecFindDecoderByName = unsafe extern "C" fn(*const c_char) -> *const c_void;
type FnAvcodecAllocContext3 = unsafe extern "C" fn(*const c_void) -> *mut c_void;
type FnAvcodecFreeContext = unsafe extern "C" fn(*mut *mut c_void);
type FnAvcodecOpen2 =
    unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> c_int;
type FnAvcodecSendPacket = unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int;
type FnAvcodecReceiveFrame = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type FnAvcodecFlushBuffers = unsafe extern "C" fn(*mut c_void);

type FnAvPacketAlloc = unsafe extern "C" fn() -> *mut c_void;
type FnAvPacketFree = unsafe extern "C" fn(*mut *mut c_void);
type FnAvPacketFromData = unsafe extern "C" fn(*mut c_void, *mut u8, c_int) -> c_int;
type FnAvPacketUnref = unsafe extern "C" fn(*mut c_void);

type FnAvFrameAlloc = unsafe extern "C" fn() -> *mut c_void;
type FnAvFrameFree = unsafe extern "C" fn(*mut *mut c_void);
type FnAvFrameUnref = unsafe extern "C" fn(*mut c_void);

type FnAvMalloc = unsafe extern "C" fn(usize) -> *mut u8;
type FnAvFree = unsafe extern "C" fn(*mut c_void);
type FnAvDictSet =
    unsafe extern "C" fn(*mut *mut c_void, *const c_char, *const c_char, c_int) -> c_int;
type FnAvDictFree = unsafe extern "C" fn(*mut *mut c_void);
type FnAvGetPixFmt = unsafe extern "C" fn(*const c_char) -> c_int;
type FnAvLogSetLevel = unsafe extern "C" fn(c_int);

type FnSwsGetCachedContext = unsafe extern "C" fn(
    *mut c_void,
    c_int,
    c_int,
    c_int,
    c_int,
    c_int,
    c_int,
    c_int,
    *mut c_void,
    *mut c_void,
    *const f64,
) -> *mut c_void;
type FnSwsScale = unsafe extern "C" fn(
    *mut c_void,
    *const *const u8,
    *const c_int,
    c_int,
    c_int,
    *const *mut u8,
    *const c_int,
) -> c_int;
type FnSwsFreeContext = unsafe extern "C" fn(*mut c_void);
type FnSwsGetColorspaceDetails = unsafe extern "C" fn(
    *mut c_void,
    *mut *mut c_int,
    *mut c_int,
    *mut *mut c_int,
    *mut c_int,
    *mut c_int,
    *mut c_int,
    *mut c_int,
) -> c_int;
type FnSwsSetColorspaceDetails = unsafe extern "C" fn(
    *mut c_void,
    *const c_int,
    c_int,
    *const c_int,
    c_int,
    c_int,
    c_int,
    c_int,
) -> c_int;

struct SwscaleFfi {
    sws_get_cached_context: FnSwsGetCachedContext,
    sws_scale: FnSwsScale,
    sws_free_context: FnSwsFreeContext,
    sws_get_colorspace_details: Option<FnSwsGetColorspaceDetails>,
    sws_set_colorspace_details: Option<FnSwsSetColorspaceDetails>,
}

struct FfmpegFfi {
    avcodec_find_decoder_by_name: FnAvcodecFindDecoderByName,
    avcodec_alloc_context3: FnAvcodecAllocContext3,
    avcodec_free_context: FnAvcodecFreeContext,
    avcodec_open2: FnAvcodecOpen2,
    avcodec_send_packet: FnAvcodecSendPacket,
    avcodec_receive_frame: FnAvcodecReceiveFrame,
    avcodec_flush_buffers: Option<FnAvcodecFlushBuffers>,
    av_packet_alloc: FnAvPacketAlloc,
    av_packet_free: FnAvPacketFree,
    av_packet_from_data: FnAvPacketFromData,
    av_packet_unref: FnAvPacketUnref,
    av_frame_alloc: FnAvFrameAlloc,
    av_frame_free: FnAvFrameFree,
    av_frame_unref: FnAvFrameUnref,
    av_malloc: FnAvMalloc,
    av_free: FnAvFree,
    av_dict_set: FnAvDictSet,
    av_dict_free: FnAvDictFree,
    pix_fmt_rgba: c_int,
    pix_fmt_yuv420p: c_int,
    pix_fmt_yuvj420p: c_int,
    pix_fmt_yuv422p: c_int,
    pix_fmt_yuvj422p: c_int,
    pix_fmt_yuv444p: c_int,
    pix_fmt_yuvj444p: c_int,
    swscale: Option<SwscaleFfi>,
}

unsafe impl Send for FfmpegFfi {}
unsafe impl Sync for FfmpegFfi {}

static FFMPEG_FFI: OnceLock<Option<FfmpegFfi>> = OnceLock::new();

#[cfg(unix)]
unsafe fn dlopen_any(candidates: &[&str]) -> *mut c_void {
    for &name in candidates {
        if let Ok(cstr) = CString::new(name) {
            let handle = libc::dlopen(cstr.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if !handle.is_null() {
                return handle;
            }
        }
    }
    ptr::null_mut()
}

#[cfg(unix)]
unsafe fn load_sym<T: Copy>(handle: *mut c_void, name: &[u8]) -> Option<T> {
    let raw = libc::dlsym(handle, name.as_ptr() as *const c_char);
    if raw.is_null() {
        None
    } else {
        Some(std::mem::transmute_copy::<*mut c_void, T>(&raw))
    }
}

#[cfg(not(unix))]
fn get_ffi() -> Option<&'static FfmpegFfi> {
    None
}

#[cfg(unix)]
fn get_ffi() -> Option<&'static FfmpegFfi> {
    FFMPEG_FFI
        .get_or_init(|| unsafe {
            #[cfg(target_os = "macos")]
            const PAIRS: &[(&str, &str)] = &[
                ("/opt/homebrew/lib/libavcodec.dylib", "/opt/homebrew/lib/libswscale.dylib"),
                ("/usr/local/lib/libavcodec.dylib", "/usr/local/lib/libswscale.dylib"),
                ("libavcodec.62.dylib", "libswscale.9.dylib"),
                ("libavcodec.61.dylib", "libswscale.8.dylib"),
                ("libavcodec.60.dylib", "libswscale.7.dylib"),
                ("libavcodec.dylib", "libswscale.dylib"),
            ];
            #[cfg(not(target_os = "macos"))]
            const PAIRS: &[(&str, &str)] = &[
                ("libavcodec.so.63", "libswscale.so.10"),
                ("libavcodec.so.62", "libswscale.so.9"),
                ("libavcodec.so.61", "libswscale.so.8"),
                ("libavcodec.so.60", "libswscale.so.7"),
                ("libavcodec.so.59", "libswscale.so.6"),
                ("libavcodec.so.58", "libswscale.so.5"),
                ("libavcodec.so", "libswscale.so"),
            ];

            let mut avc: *mut c_void = ptr::null_mut();
            let mut sws_handle: *mut c_void = ptr::null_mut();
            for &(avc_name, sws_name) in PAIRS {
                let h = dlopen_any(&[avc_name]);
                if !h.is_null() {
                    avc = h;
                    sws_handle = dlopen_any(&[sws_name]);
                    break;
                }
            }
            if avc.is_null() {
                return None;
            }
            if sws_handle.is_null() {
                #[cfg(target_os = "macos")]
                {
                    sws_handle = dlopen_any(&[
                        "/opt/homebrew/lib/libswscale.dylib",
                        "/usr/local/lib/libswscale.dylib",
                        "libswscale.9.dylib",
                        "libswscale.8.dylib",
                        "libswscale.7.dylib",
                        "libswscale.dylib",
                    ]);
                }
                #[cfg(not(target_os = "macos"))]
                {
                    sws_handle = dlopen_any(&[
                        "libswscale.so.10",
                        "libswscale.so.9",
                        "libswscale.so.8",
                        "libswscale.so.7",
                        "libswscale.so.6",
                        "libswscale.so.5",
                        "libswscale.so",
                    ]);
                }
            }

            if let Some(av_log_set_level) = load_sym::<FnAvLogSetLevel>(avc, b"av_log_set_level\0")
            {
                av_log_set_level(AV_LOG_ERROR);
            }

            let av_get_pix_fmt: FnAvGetPixFmt = load_sym(avc, b"av_get_pix_fmt\0")?;
            let pix_fmt_rgba = av_get_pix_fmt(b"rgba\0".as_ptr() as *const c_char);
            if pix_fmt_rgba < 0 {
                return None;
            }
            let pix_fmt_yuv420p = av_get_pix_fmt(b"yuv420p\0".as_ptr() as *const c_char);
            let pix_fmt_yuvj420p = av_get_pix_fmt(b"yuvj420p\0".as_ptr() as *const c_char);
            let pix_fmt_yuv422p = av_get_pix_fmt(b"yuv422p\0".as_ptr() as *const c_char);
            let pix_fmt_yuvj422p = av_get_pix_fmt(b"yuvj422p\0".as_ptr() as *const c_char);
            let pix_fmt_yuv444p = av_get_pix_fmt(b"yuv444p\0".as_ptr() as *const c_char);
            let pix_fmt_yuvj444p = av_get_pix_fmt(b"yuvj444p\0".as_ptr() as *const c_char);

            let swscale = if !sws_handle.is_null() {
                match (
                    load_sym(sws_handle, b"sws_getCachedContext\0"),
                    load_sym(sws_handle, b"sws_scale\0"),
                    load_sym(sws_handle, b"sws_freeContext\0"),
                ) {
                    (Some(sws_get_cached_context), Some(sws_scale), Some(sws_free_context)) => {
                        Some(SwscaleFfi {
                            sws_get_cached_context,
                            sws_scale,
                            sws_free_context,
                            sws_get_colorspace_details: load_sym(
                                sws_handle,
                                b"sws_getColorspaceDetails\0",
                            ),
                            sws_set_colorspace_details: load_sym(
                                sws_handle,
                                b"sws_setColorspaceDetails\0",
                            ),
                        })
                    }
                    _ => None,
                }
            } else {
                None
            };

            Some(FfmpegFfi {
                avcodec_find_decoder_by_name: load_sym(avc, b"avcodec_find_decoder_by_name\0")?,
                avcodec_alloc_context3: load_sym(avc, b"avcodec_alloc_context3\0")?,
                avcodec_free_context: load_sym(avc, b"avcodec_free_context\0")?,
                avcodec_open2: load_sym(avc, b"avcodec_open2\0")?,
                avcodec_send_packet: load_sym(avc, b"avcodec_send_packet\0")?,
                avcodec_receive_frame: load_sym(avc, b"avcodec_receive_frame\0")?,
                avcodec_flush_buffers: load_sym(avc, b"avcodec_flush_buffers\0"),
                av_packet_alloc: load_sym(avc, b"av_packet_alloc\0")?,
                av_packet_free: load_sym(avc, b"av_packet_free\0")?,
                av_packet_from_data: load_sym(avc, b"av_packet_from_data\0")?,
                av_packet_unref: load_sym(avc, b"av_packet_unref\0")?,
                av_frame_alloc: load_sym(avc, b"av_frame_alloc\0")?,
                av_frame_free: load_sym(avc, b"av_frame_free\0")?,
                av_frame_unref: load_sym(avc, b"av_frame_unref\0")?,
                av_malloc: load_sym(avc, b"av_malloc\0")?,
                av_free: load_sym(avc, b"av_free\0")?,
                av_dict_set: load_sym(avc, b"av_dict_set\0")?,
                av_dict_free: load_sym(avc, b"av_dict_free\0")?,
                pix_fmt_rgba,
                pix_fmt_yuv420p,
                pix_fmt_yuvj420p,
                pix_fmt_yuv422p,
                pix_fmt_yuvj422p,
                pix_fmt_yuv444p,
                pix_fmt_yuvj444p,
                swscale,
            })
        })
        .as_ref()
}

fn normalize_decoder_name(raw: &str) -> &'static [u8] {
    let s = raw.trim().to_ascii_lowercase();
    if s.starts_with("hev1") || s.starts_with("hvc1") || s == "hevc" || s == "h265" {
        b"hevc\0"
    } else if s.starts_with("vp09") || s == "vp9" {
        b"vp9\0"
    } else if s.starts_with("vp08") || s == "vp8" {
        b"vp8\0"
    } else {
        b"h264\0"
    }
}

fn fit_dimensions(src_w: c_int, src_h: c_int, max_dim: u32) -> (c_int, c_int) {
    if max_dim == 0 {
        return (src_w, src_h);
    }
    let max_src = src_w.max(src_h) as f64;
    if max_src <= max_dim as f64 {
        return (src_w, src_h);
    }
    let scale = (max_dim as f64) / max_src;
    let even = |v: f64| -> c_int {
        let n = (v.round() as c_int).max(2);
        if n % 2 != 0 { n - 1 } else { n }
    };
    (even((src_w as f64) * scale), even((src_h as f64) * scale))
}

unsafe fn yuv420p_to_rgba_fallback(
    ffi: &FfmpegFfi,
    fp: &AVFramePrefix,
    width: usize,
    height: usize,
) -> Option<Vec<u8>> {
    let is_yuv420 = fp.format == ffi.pix_fmt_yuv420p || fp.format == ffi.pix_fmt_yuvj420p;
    if !is_yuv420 || fp.data[0].is_null() || fp.data[1].is_null() || fp.data[2].is_null() {
        return None;
    }
    let ys = fp.linesize[0] as isize;
    let us = fp.linesize[1] as isize;
    let vs = fp.linesize[2] as isize;
    let chroma_w = width.div_ceil(2);
    if ys <= 0 || (ys as usize) < width || us <= 0 || (us as usize) < chroma_w || vs <= 0 || (vs as usize) < chroma_w {
        return None;
    }
    let full_range = fp.format == ffi.pix_fmt_yuvj420p;
    let mut out = vec![0u8; width * height * 4];

    for y in 0..height {
        let y_row = fp.data[0].offset((y as isize) * ys);
        let u_row = fp.data[1].offset(((y / 2) as isize) * us);
        let v_row = fp.data[2].offset(((y / 2) as isize) * vs);
        let dst_row = &mut out[y * width * 4..(y + 1) * width * 4];

        for x in 0..width {
            let uu = (*u_row.add(x / 2) as i32) - 128;
            let vv = (*v_row.add(x / 2) as i32) - 128;
            let (r, g, b) = if full_range {
                let yy = (*y_row.add(x) as i32) << 8;
                let r = ((yy + 359 * vv + 128) >> 8).clamp(0, 255) as u8;
                let g = ((yy - 88 * uu - 183 * vv + 128) >> 8).clamp(0, 255) as u8;
                let b = ((yy + 454 * uu + 128) >> 8).clamp(0, 255) as u8;
                (r, g, b)
            } else {
                let yy = (*y_row.add(x) as i32) - 16;
                let c = 298 * yy.max(0);
                let r = ((c + 409 * vv + 128) >> 8).clamp(0, 255) as u8;
                let g = ((c - 100 * uu - 208 * vv + 128) >> 8).clamp(0, 255) as u8;
                let b = ((c + 516 * uu + 128) >> 8).clamp(0, 255) as u8;
                (r, g, b)
            };
            let di = x * 4;
            dst_row[di] = r;
            dst_row[di + 1] = g;
            dst_row[di + 2] = b;
            dst_row[di + 3] = 255;
        }
    }
    Some(out)
}

#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub struct LiveVideoDecoder {
    ffi: &'static FfmpegFfi,
    ctx: *mut c_void,
    pkt: *mut c_void,
    frame_cur: *mut c_void,
    frame_tmp: *mut c_void,
    sws_ctx: *mut c_void,
    sws_buf: *mut u8,
    sws_buf_cap: usize,
    hevc: bool,
}

unsafe impl Send for LiveVideoDecoder {}

impl Drop for LiveVideoDecoder {
    fn drop(&mut self) {
        unsafe {
            if !self.sws_buf.is_null() {
                (self.ffi.av_free)(self.sws_buf as *mut c_void);
                self.sws_buf = ptr::null_mut();
                self.sws_buf_cap = 0;
            }
            if !self.sws_ctx.is_null() {
                if let Some(sws) = &self.ffi.swscale {
                    (sws.sws_free_context)(self.sws_ctx);
                }
                self.sws_ctx = ptr::null_mut();
            }
            if !self.frame_tmp.is_null() {
                (self.ffi.av_frame_free)(&mut self.frame_tmp);
            }
            if !self.frame_cur.is_null() {
                (self.ffi.av_frame_free)(&mut self.frame_cur);
            }
            if !self.pkt.is_null() {
                (self.ffi.av_packet_free)(&mut self.pkt);
            }
            if !self.ctx.is_null() {
                (self.ffi.avcodec_free_context)(&mut self.ctx);
            }
        }
    }
}

impl LiveVideoDecoder {
    pub fn is_available() -> bool {
        get_ffi().is_some()
    }

    pub fn new(hevc: bool) -> Result<Self, String> {
        Self::new_by_name(if hevc { "hevc" } else { "h264" })
    }

    pub fn new_by_name(codec_raw: &str) -> Result<Self, String> {
        let ffi = get_ffi()
            .ok_or_else(|| "không tìm thấy thư viện libavcodec trên hệ thống".to_string())?;
        let dec_name = normalize_decoder_name(codec_raw);
        let hevc = dec_name == b"hevc\0";

        unsafe {
            let av_codec = (ffi.avcodec_find_decoder_by_name)(dec_name.as_ptr() as *const c_char);
            if av_codec.is_null() {
                return Err(format!("libavcodec không hỗ trợ codec {codec_raw}"));
            }

            let mut ctx = (ffi.avcodec_alloc_context3)(av_codec);
            if ctx.is_null() {
                return Err("avcodec_alloc_context3 thất bại".into());
            }

            let mut opts: *mut c_void = ptr::null_mut();
            (ffi.av_dict_set)(
                &mut opts,
                b"flags\0".as_ptr() as *const c_char,
                b"+low_delay\0".as_ptr() as *const c_char,
                0,
            );
            (ffi.av_dict_set)(
                &mut opts,
                b"threads\0".as_ptr() as *const c_char,
                b"1\0".as_ptr() as *const c_char,
                0,
            );
            let open_rc = (ffi.avcodec_open2)(ctx, av_codec, &mut opts);
            (ffi.av_dict_free)(&mut opts);
            if open_rc < 0 {
                (ffi.avcodec_free_context)(&mut ctx);
                return Err(format!("avcodec_open2 thất bại: {open_rc}"));
            }

            let mut pkt = (ffi.av_packet_alloc)();
            if pkt.is_null() {
                (ffi.avcodec_free_context)(&mut ctx);
                return Err("av_packet_alloc thất bại".into());
            }

            let mut frame_cur = (ffi.av_frame_alloc)();
            if frame_cur.is_null() {
                (ffi.av_packet_free)(&mut pkt);
                (ffi.avcodec_free_context)(&mut ctx);
                return Err("av_frame_alloc thất bại".into());
            }

            let frame_tmp = (ffi.av_frame_alloc)();
            if frame_tmp.is_null() {
                (ffi.av_frame_free)(&mut frame_cur);
                (ffi.av_packet_free)(&mut pkt);
                (ffi.avcodec_free_context)(&mut ctx);
                return Err("av_frame_alloc thất bại".into());
            }

            Ok(Self {
                ffi,
                ctx,
                pkt,
                frame_cur,
                frame_tmp,
                sws_ctx: ptr::null_mut(),
                sws_buf: ptr::null_mut(),
                sws_buf_cap: 0,
                hevc,
            })
        }
    }

    pub fn is_hevc(&self) -> bool {
        self.hevc
    }

    pub fn reset(&mut self) {
        if !self.ctx.is_null() {
            if let Some(flush) = self.ffi.avcodec_flush_buffers {
                unsafe { flush(self.ctx) };
            }
        }
    }

    pub fn decode_rgba_scaled(&mut self, packet: &[u8], max_dim: u32) -> Option<DecodedFrame> {
        if packet.is_empty() || self.ctx.is_null() || self.pkt.is_null() || self.frame_cur.is_null()
        {
            return None;
        }

        unsafe {
            let alloc_len = packet.len().checked_add(AV_INPUT_BUFFER_PADDING_SIZE)?;
            let mem = (self.ffi.av_malloc)(alloc_len);
            if mem.is_null() {
                return None;
            }
            ptr::copy_nonoverlapping(packet.as_ptr(), mem, packet.len());
            ptr::write_bytes(mem.add(packet.len()), 0, AV_INPUT_BUFFER_PADDING_SIZE);

            if (self.ffi.av_packet_from_data)(self.pkt, mem, packet.len() as c_int) < 0 {
                (self.ffi.av_free)(mem as *mut c_void);
                return None;
            }

            let send_rc = (self.ffi.avcodec_send_packet)(self.ctx, self.pkt);
            (self.ffi.av_packet_unref)(self.pkt);
            if send_rc < 0 {
                return None;
            }

            if (self.ffi.avcodec_receive_frame)(self.ctx, self.frame_cur) != 0 {
                return None;
            }

            while !self.frame_tmp.is_null()
                && (self.ffi.avcodec_receive_frame)(self.ctx, self.frame_tmp) == 0
            {
                (self.ffi.av_frame_unref)(self.frame_cur);
                std::mem::swap(&mut self.frame_cur, &mut self.frame_tmp);
            }

            let fp = &*(self.frame_cur as *const AVFramePrefix);
            let src_w = fp.width;
            let src_h = fp.height;
            if src_w <= 0 || src_w > 4096 || src_h <= 0 || src_h > 4096 || fp.data[0].is_null() {
                (self.ffi.av_frame_unref)(self.frame_cur);
                return None;
            }

            let (mut dst_w, mut dst_h) = fit_dimensions(src_w, src_h, max_dim);
            let mut rgba_opt: Option<Vec<u8>> = None;

            if let Some(sws) = &self.ffi.swscale {
                let (src_fmt, is_jpeg_range) =
                    if fp.format == self.ffi.pix_fmt_yuvj420p && self.ffi.pix_fmt_yuv420p >= 0 {
                        (self.ffi.pix_fmt_yuv420p, true)
                    } else if fp.format == self.ffi.pix_fmt_yuvj422p
                        && self.ffi.pix_fmt_yuv422p >= 0
                    {
                        (self.ffi.pix_fmt_yuv422p, true)
                    } else if fp.format == self.ffi.pix_fmt_yuvj444p
                        && self.ffi.pix_fmt_yuv444p >= 0
                    {
                        (self.ffi.pix_fmt_yuv444p, true)
                    } else {
                        (fp.format, false)
                    };

                let sws_flags = if dst_w != src_w || dst_h != src_h {
                    SWS_BICUBIC
                } else {
                    SWS_BILINEAR
                };
                let ctx = (sws.sws_get_cached_context)(
                    self.sws_ctx,
                    src_w,
                    src_h,
                    src_fmt,
                    dst_w,
                    dst_h,
                    self.ffi.pix_fmt_rgba,
                    sws_flags,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null(),
                );
                if !ctx.is_null() {
                    self.sws_ctx = ctx;
                    if let (Some(get_cs), Some(set_cs)) = (
                        sws.sws_get_colorspace_details,
                        sws.sws_set_colorspace_details,
                    ) {
                        let mut inv_table: *mut c_int = ptr::null_mut();
                        let mut src_range: c_int = 0;
                        let mut table: *mut c_int = ptr::null_mut();
                        let mut dst_range: c_int = 0;
                        let mut brightness: c_int = 0;
                        let mut contrast: c_int = 0;
                        let mut saturation: c_int = 0;
                        if get_cs(
                            ctx,
                            &mut inv_table,
                            &mut src_range,
                            &mut table,
                            &mut dst_range,
                            &mut brightness,
                            &mut contrast,
                            &mut saturation,
                        ) >= 0
                            && !inv_table.is_null()
                            && !table.is_null()
                        {
                            let want_src_range = if is_jpeg_range { 1 } else { src_range };
                            let _ = set_cs(
                                ctx,
                                inv_table as *const c_int,
                                want_src_range,
                                table as *const c_int,
                                1,
                                brightness,
                                contrast,
                                saturation,
                            );
                        }
                    }

                    // libswscale x86_64 AVX2/AVX-512 converters write 64-byte SIMD chunks per loop
                    // iteration and may overshoot unaligned row widths (e.g. portrait 360x640 / 540x960
                    // from mobile cameras where 360 % 16 == 8 and 540 % 16 == 12). Always scale into a
                    // 64-byte-aligned `av_malloc` scratch buffer with 64-byte-multiple row stride + 256B
                    // tail guard, then pack `dst_w * 4` bytes per row into `DecodedFrame.rgba`.
                    let row_bytes = (dst_w as usize) * 4;
                    let aligned_stride = (row_bytes + (SWS_ROW_ALIGN - 1)) & !(SWS_ROW_ALIGN - 1);
                    if let Some(needed) = aligned_stride
                        .checked_mul(dst_h as usize)
                        .and_then(|n| n.checked_add(SWS_TAIL_PADDING))
                    {
                        if self.sws_buf.is_null() || self.sws_buf_cap < needed {
                            if !self.sws_buf.is_null() {
                                (self.ffi.av_free)(self.sws_buf as *mut c_void);
                            }
                            self.sws_buf = (self.ffi.av_malloc)(needed);
                            self.sws_buf_cap = if self.sws_buf.is_null() { 0 } else { needed };
                        }
                        if !self.sws_buf.is_null() {
                            let dst_data: [*mut u8; 4] = [
                                self.sws_buf,
                                ptr::null_mut(),
                                ptr::null_mut(),
                                ptr::null_mut(),
                            ];
                            let dst_linesize: [c_int; 4] = [aligned_stride as c_int, 0, 0, 0];
                            let src_data = fp.data.as_ptr() as *const *const u8;
                            let scaled_h = (sws.sws_scale)(
                                ctx,
                                src_data,
                                fp.linesize.as_ptr(),
                                0,
                                src_h,
                                dst_data.as_ptr(),
                                dst_linesize.as_ptr(),
                            );
                            if scaled_h == dst_h {
                                let total_bytes = row_bytes * (dst_h as usize);
                                let mut out = vec![0u8; total_bytes];
                                if aligned_stride == row_bytes {
                                    ptr::copy_nonoverlapping(
                                        self.sws_buf,
                                        out.as_mut_ptr(),
                                        total_bytes,
                                    );
                                } else {
                                    for y in 0..(dst_h as usize) {
                                        ptr::copy_nonoverlapping(
                                            self.sws_buf.add(y * aligned_stride),
                                            out.as_mut_ptr().add(y * row_bytes),
                                            row_bytes,
                                        );
                                    }
                                }
                                rgba_opt = Some(out);
                            }
                        }
                    }
                }
            }

            if rgba_opt.is_none() {
                dst_w = src_w;
                dst_h = src_h;
                rgba_opt = yuv420p_to_rgba_fallback(self.ffi, fp, src_w as usize, src_h as usize);
            }

            (self.ffi.av_frame_unref)(self.frame_cur);

            rgba_opt.map(|rgba| DecodedFrame {
                width: dst_w as u32,
                height: dst_h as u32,
                rgba,
            })
        }
    }
}

/// Giao thức giải mã khung video qua đường ống nhị phân (`--decode-pipe [h264|hevc]`):
/// - Stdin: lặp `[u32_le payload_len][payload_bytes]`
/// - Stdout: mỗi frame giải mã xong xuất ngay `[u32_le width][u32_le height][rgba_bytes]`
pub fn run_decode_pipe(codec_raw: &str) -> u8 {
    let mut decoder = match LiveVideoDecoder::new_by_name(codec_raw) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("zcall-engine decode-pipe: {e}");
            return 1;
        }
    };

    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut hdr = [0u8; 4];
    let mut pkt_buf = Vec::with_capacity(64 * 1024);

    loop {
        match stdin.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return 0,
            Err(_) => return 0,
        }
        let len = u32::from_le_bytes(hdr) as usize;
        if len == 0 {
            decoder.reset();
            continue;
        }
        if len > 8 * 1024 * 1024 {
            return 2;
        }
        pkt_buf.resize(len, 0);
        if stdin.read_exact(&mut pkt_buf).is_err() {
            return 0;
        }
        if let Some(frame) = decoder.decode_rgba_scaled(&pkt_buf, 960) {
            let mut out_hdr = [0u8; 8];
            out_hdr[0..4].copy_from_slice(&frame.width.to_le_bytes());
            out_hdr[4..8].copy_from_slice(&frame.height.to_le_bytes());
            if stdout.write_all(&out_hdr).is_err()
                || stdout.write_all(&frame.rgba).is_err()
                || stdout.flush().is_err()
            {
                return 0;
            }
        }
    }
}
