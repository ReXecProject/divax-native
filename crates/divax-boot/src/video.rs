//! SceVideodec / SceAvcdec on the host: decoders are created and sized per the SceVideodec ABI,
//! and every access unit given to `sceAvcdecDecode` is decoded by the platform's decoder
//! (VideoToolbox on macOS, libavcodec on Linux; black frames where there is none) at the stream's size.

use divax_rt::GuestMemory;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

pub(crate) fn trace_video() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_VIDEO").is_some_and(|v| v != "0"))
}

const SCE_AVCDEC_ERROR_INVALID_PARAM: u32 = 0x8062_0002;
const SCE_AVCDEC_ERROR_INVALID_POINTER: u32 = 0x8062_0009;
const SCE_VIDEODEC_TYPE_HW_AVCDEC: u32 = 0x1001;

// Pixel types of `SceAvcdecFrame`.
const PIXEL_BGRA8888: u32 = 0x08;
const PIXEL_YUV420_RASTER: u32 = 0x10;
const PIXEL_YUV420_PACKED_RASTER: u32 = 0x20;

/// Offsets in `SceAvcdecPicture`: size, then the frame (pixel type, pitch, width, height,
/// horizontal and vertical size, four crop offsets, 16 option bytes, two picture pointers), then
/// the info block whose timestamp is at 92.
const PIC_PIXEL_TYPE: u32 = 4;
const PIC_PITCH: u32 = 8;
const PIC_FRAME_WIDTH: u32 = 12;
const PIC_FRAME_HEIGHT: u32 = 16;
const PIC_HORIZONTAL: u32 = 20;
const PIC_VERTICAL: u32 = 24;
const PIC_ALPHA: u32 = 44;
const PIC_PLANES: u32 = 60;
const PIC_PTS: u32 = 92;

/// `SceAvcdecAu` offsets: `pts` (8 B), `dts` (8 B), `es.pBuf` (4 B at 16), `es.size` (4 B at 20).
const AU_ES_BUF: u32 = 16;
const AU_ES_SIZE: u32 = 20;

/// One decoded picture, from the platform decoder (`divax-video`).
use divax_video::DecodedFrame;
pub(crate) use divax_video::parse_annex_b;

struct Decoder {
    width: u32,
    height: u32,
    /// The last picture's timestamp, and whether a decode happened since the last stop.
    pts: (u32, u32),
    running: bool,
    last_frame: Option<DecodedFrame>,
    /// Pictures held back to come out in display order.
    order: crate::avc_order::DisplayOrder<DecodedFrame>,
    host: host::HostDecoder,
}

/// When (ns since boot) the game last decoded a picture; `0` = never.
static LAST_DECODE_NS: AtomicU64 = AtomicU64::new(0);
/// Number of currently active AVC decoders between first decode and `avc_stop`/`avc_delete`.
static RUNNING_DECODERS: AtomicU32 = AtomicU32::new(0);

/// Whether a movie is actively playing frames now (recent decode activity).
pub fn playing() -> bool {
    movie_playing(crate::devices::boot_time().elapsed().as_nanos() as u64)
}

/// Whether a movie is actively decoding frames: uses a 500 ms decode recency window so
/// pre-created/warmed decoders idle during a 3D intro do not trigger movie frame pacing.
pub(crate) fn movie_playing(now_ns: u64) -> bool {
    let last = LAST_DECODE_NS.load(Ordering::Relaxed);
    last != 0 && now_ns.saturating_sub(last) < 500_000_000
}

/// Whether any AVC decoder is currently alive or recently decoded frames (used to skip
/// write-watch protection on large video frame buffers while a decoder is resident).
pub fn decoder_active() -> bool {
    RUNNING_DECODERS.load(Ordering::Relaxed) > 0 || playing()
}

fn decoders() -> std::sync::MutexGuard<'static, HashMap<u32, Decoder>> {
    static D: OnceLock<Mutex<HashMap<u32, Decoder>>> = OnceLock::new();
    D.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// The platform's H.264 decoder, from its own crate under
/// `crates/platform/<os>/divax-video-<os>`: VideoToolbox on macOS, libavcodec
/// on Linux, Media Foundation on Windows, MediaCodec on Android.
#[cfg(target_os = "macos")]
mod host {
    pub use divax_video_macos::HostDecoder;
}
#[cfg(target_os = "linux")]
mod host {
    pub use divax_video_linux::HostDecoder;
}
#[cfg(target_os = "android")]
mod host {
    pub use divax_video_android::HostDecoder;
}
#[cfg(windows)]
mod host {
    pub use divax_video_windows::HostDecoder;
}

/// Bytes of one YUV 4:2:0 picture.
fn picture_bytes(width: u32, height: u32) -> u32 {
    width * height * 3 / 2
}

fn rd(mem: &GuestMemory, addr: u32) -> u32 {
    mem.read_u32(addr).unwrap_or(0)
}

fn wr(mem: &mut GuestMemory, addr: u32, value: u32) {
    let _ = mem.write_u32(addr, value);
}

fn wbytes(mem: &mut GuestMemory, addr: u32, bytes: &[u8]) {
    let _ = mem.write_bytes(addr, bytes);
}

/// `SceAvcdecQueryDecoderInfo` (horizontal, vertical, reference frames) within the hardware's
/// limits: up to 1920×1088 and 1280×720 pixels, 16 reference frames.
fn query(mem: &GuestMemory, info: u32) -> Option<(u32, u32, u32)> {
    let w = rd(mem, info);
    let h = rd(mem, info + 4);
    let refs = rd(mem, info + 8);
    (w <= 1920 && h <= 1088 && w * h <= 1280 * 720 && refs <= 16).then_some((w, h, refs))
}

pub(crate) fn avc_query_mem_size(mem: &mut GuestMemory, kind: u32, info: u32, out: u32) -> u32 {
    if kind != SCE_VIDEODEC_TYPE_HW_AVCDEC {
        return SCE_AVCDEC_ERROR_INVALID_PARAM;
    }
    if info == 0 || out == 0 {
        return SCE_AVCDEC_ERROR_INVALID_POINTER;
    }
    let Some((w, h, refs)) = query(mem, info) else {
        return SCE_AVCDEC_ERROR_INVALID_PARAM;
    };
    let size = (picture_bytes(w, h) * refs.max(1)).next_multiple_of(0x4_0000);
    wr(mem, out, size);
    if trace_video() {
        eprintln!(
            "[video] query_decoder_mem_size kind=0x{kind:x} {w}x{h} refs={refs} out=0x{out:08x} size=0x{size:x}"
        );
    }
    0
}

pub(crate) fn avc_create(mem: &mut GuestMemory, kind: u32, ctrl: u32, info: u32) -> u32 {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x0080_0001);
    if kind != SCE_VIDEODEC_TYPE_HW_AVCDEC {
        return SCE_AVCDEC_ERROR_INVALID_PARAM;
    }
    if ctrl == 0 || info == 0 {
        return SCE_AVCDEC_ERROR_INVALID_POINTER;
    }
    let Some((width, height, _)) = query(mem, info) else {
        return SCE_AVCDEC_ERROR_INVALID_PARAM;
    };
    let handle = NEXT.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
    decoders().insert(
        handle,
        Decoder {
            width,
            height,
            pts: (0, 0),
            running: false,
            last_frame: None,
            order: Default::default(),
            host: host::HostDecoder::new(),
        },
    );
    wr(mem, ctrl, handle);
    if trace_video() {
        eprintln!(
            "[video] create_decoder kind=0x{kind:x} ctrl=0x{ctrl:08x} {width}x{height} handle=0x{handle:x}"
        );
    }
    0
}

fn write_decoded_or_black(
    mem: &mut GuestMemory,
    array: u32,
    width: u32,
    height: u32,
    frame: Option<&DecodedFrame>,
    pts: (u32, u32),
) {
    if rd(mem, array + 4) == 0 {
        return;
    }
    let list = rd(mem, array + 8);
    if list == 0 {
        return;
    }
    let picture = rd(mem, list);
    if picture == 0 {
        return;
    }
    let pixel = rd(mem, picture + PIC_PIXEL_TYPE);
    let out_w = frame.map_or(width, |f| f.width);
    let out_h = frame.map_or(height, |f| f.height);
    let pitch = out_w;
    let rows = out_h;
    let plane = rd(mem, picture + PIC_PLANES);

    // A picture left on the GPU: published under the plane's address, the memory untouched.
    #[cfg(target_os = "linux")]
    if plane != 0
        && let Some(gpu) = frame.and_then(|f| f.gpu.as_ref())
    {
        let fits = pixel & PIXEL_YUV420_PACKED_RASTER != 0
            && frame.is_some_and(|f| f.width == pitch && f.height == rows);
        let published = fits
            && divax_engine::video_frames::accepted()
            && divax_engine::video_frames::publish(plane, gpu.surface.clone(), Box::new(gpu.keep.clone()))
                .is_some();
        if published {
            if trace_video() {
                static SEEN: AtomicU32 = AtomicU32::new(0);
                if SEEN.fetch_add(1, Ordering::Relaxed) < 3 {
                    eprintln!("[video] picture published at 0x{plane:08x} ({pitch}x{rows})");
                }
            }
        } else {
            // Nothing to copy from: black, until the pictures come out as pixels again.
            divax_engine::video_frames::forget(plane);
            let luma = (pitch * rows) as usize;
            let mut b = vec![0x80u8; luma * 3 / 2];
            b[..luma].fill(0x10);
            wbytes(mem, plane, &b);
            crate::capture::invalidate_range(plane, b.len() as u32);
        }
    } else if plane != 0 {
        divax_engine::video_frames::forget(plane);
    }
    #[cfg(target_os = "linux")]
    let plane = if frame.is_some_and(|f| f.gpu.is_some()) { 0 } else { plane };
    if plane != 0 {
        let luma = (pitch * rows) as usize;
        let bytes = if pixel & (PIXEL_YUV420_RASTER | PIXEL_YUV420_PACKED_RASTER) != 0 {
            let mut b = vec![0x80u8; luma * 3 / 2];
            b[..luma].fill(0x10);
            if let Some(f) = frame {
                let copy_w = (f.width.min(pitch)) as usize;
                let copy_h = (f.height.min(rows)) as usize;
                for y in 0..copy_h {
                    let src = &f.y_plane[y * f.width as usize..][..copy_w];
                    b[y * pitch as usize..][..copy_w].copy_from_slice(src);
                }
                let ch = copy_h / 2;
                if pixel & PIXEL_YUV420_PACKED_RASTER != 0 {
                    for y in 0..ch {
                        let src = &f.uv_plane[y * f.width as usize..][..copy_w];
                        b[luma + y * pitch as usize..][..copy_w].copy_from_slice(src);
                    }
                } else {
                    let u_base = luma;
                    let v_base = luma + luma / 4;
                    let half_p = (pitch / 2) as usize;
                    let half_w = copy_w / 2;
                    for y in 0..ch {
                        let uv = &f.uv_plane[y * f.width as usize..][..copy_w];
                        for x in 0..half_w {
                            b[u_base + y * half_p + x] = uv[x * 2];
                            b[v_base + y * half_p + x] = uv[x * 2 + 1];
                        }
                    }
                }
            }
            b
        } else {
            let alpha = mem.read_u8(picture + PIC_ALPHA).unwrap_or(0xFF);
            let mut b = vec![0u8; luma * 4];
            if let Some(f) = frame {
                let copy_w = (f.width.min(pitch)) as usize;
                let copy_h = (f.height.min(rows)) as usize;
                let bgra = (pixel & PIXEL_BGRA8888) != 0;
                for y in 0..copy_h {
                    for x in 0..copy_w {
                        let yv = f.y_plane[y * f.width as usize + x];
                        let uv_at = (y / 2) * f.width as usize + (x & !1);
                        let (u, v) = (f.uv_plane[uv_at], f.uv_plane[uv_at + 1]);
                        let c = (f32::from(yv) - 16.0).max(0.0) * (255.0 / 219.0);
                        let d = f32::from(u) - 128.0;
                        let e = f32::from(v) - 128.0;
                        let r = (c + 1.792_741 * e).clamp(0.0, 255.0).round() as u8;
                        let g = (c - 0.213_249 * d - 0.532_909 * e)
                            .clamp(0.0, 255.0)
                            .round() as u8;
                        let bl = (c + 2.112_402 * d).clamp(0.0, 255.0).round() as u8;
                        let at = (y * pitch as usize + x) * 4;
                        b[at..at + 4].copy_from_slice(&if bgra {
                            [bl, g, r, alpha]
                        } else {
                            [r, g, bl, alpha]
                        });
                    }
                }
            } else {
                for px in b.as_chunks_mut::<4>().0 {
                    px[3] = alpha;
                }
            }
            b
        };
        wbytes(mem, plane, &bytes);
        crate::capture::invalidate_range(plane, bytes.len() as u32);
    }
    wr(mem, picture + PIC_PITCH, pitch);
    wr(mem, picture + PIC_FRAME_WIDTH, out_w);
    wr(mem, picture + PIC_FRAME_HEIGHT, rows);
    wr(mem, picture + PIC_HORIZONTAL, out_w);
    wr(mem, picture + PIC_VERTICAL, out_h);
    // Frames carry the decoder's own counter when the game gave no timestamp; give back its -1.
    let out_pts = if pts == (u32::MAX, u32::MAX) {
        pts
    } else {
        frame.map_or(pts, |f| f.pts)
    };
    wr(mem, picture + PIC_PTS, out_pts.0);
    wr(mem, picture + PIC_PTS + 4, out_pts.1);
    let count = rd(mem, array);
    wr(mem, array, count + 1);
}

pub(crate) fn avc_decode(mem: &mut GuestMemory, ctrl: u32, au: u32, array: u32) -> u32 {
    if ctrl == 0 || au == 0 || array == 0 {
        return SCE_AVCDEC_ERROR_INVALID_POINTER;
    }
    let handle = rd(mem, ctrl);
    LAST_DECODE_NS.store(
        (crate::devices::boot_time().elapsed().as_nanos() as u64).max(1),
        Ordering::Relaxed,
    );
    let pts = (rd(mem, au), rd(mem, au + 4));
    let es_ptr = rd(mem, au + AU_ES_BUF);
    let es_size = rd(mem, au + AU_ES_SIZE).min(8 << 20);
    let es = if es_ptr != 0 && es_size > 0 {
        mem.slice(es_ptr, es_size)
            .map(<[u8]>::to_vec)
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let (w, h, frame, prev) = {
        let mut map = decoders();
        let Some(d) = map.get_mut(&handle) else {
            return SCE_AVCDEC_ERROR_INVALID_PARAM;
        };
        let nals = parse_annex_b(&es);
        if let Some((sw, sh)) = crate::avc_order::sps_coded_size(&nals)
            && sw > 0
            && sh > 0
        {
            if (sw, sh) != (d.width, d.height) {
                d.last_frame = None;
            }
            d.width = sw;
            d.height = sh;
        }
        // Decoders that give decode order get their pictures sorted here; the others already
        // sort them.
        let key = if host::HostDecoder::DISPLAY_ORDER {
            None
        } else {
            d.order.key(&nals)
        };
        // NV12 into a buffer exactly the picture's size: the picture can stay on the GPU.
        #[cfg(target_os = "linux")]
        {
            let list = rd(mem, array + 8);
            let picture = if list != 0 { rd(mem, list) } else { 0 };
            let pic_pitch = if picture != 0 { rd(mem, picture + PIC_PITCH) } else { 0 };
            let pic_rows = if picture != 0 { rd(mem, picture + PIC_FRAME_HEIGHT) } else { 0 };
            let nv12 = picture != 0
                && rd(mem, picture + PIC_PIXEL_TYPE) & PIXEL_YUV420_PACKED_RASTER != 0
                && (pic_pitch == 0 || pic_pitch == d.width)
                && (pic_rows == 0 || pic_rows == d.height)
                && rd(mem, picture + PIC_PLANES) != 0;
            d.host.want_gpu_frames(nv12);
        }
        let decoded = d.host.decode(&es, pts);
        // Decode order in, display order out.
        let decoded = match (decoded, key) {
            (Some(f), Some(k)) => d.order.push(k, f),
            (f, _) => f,
        };
        if let Some(ref f) = decoded {
            d.width = f.width;
            d.height = f.height;
            if trace_video() {
                static SHOWN: AtomicU32 = AtomicU32::new(0);
                let n = SHOWN.fetch_add(1, Ordering::Relaxed);
                if n < 40 || n.is_multiple_of(60) {
                    eprintln!(
                        "[video] output {n} order {} t={:.4}",
                        f.pts.1,
                        crate::devices::boot_time().elapsed().as_secs_f32()
                    );
                }
            }
            d.last_frame = Some(f.clone());
        }
        d.pts = pts;
        if !d.running {
            d.running = true;
            RUNNING_DECODERS.fetch_add(1, Ordering::Relaxed);
        }
        (d.width, d.height, decoded, d.last_frame.clone())
    };
    wr(mem, array, 0);
    write_decoded_or_black(mem, array, w, h, frame.as_ref().or(prev.as_ref()), pts);
    if trace_video() {
        static CALLS: AtomicU32 = AtomicU32::new(0);
        let idx = CALLS.fetch_add(1, Ordering::Relaxed);
        if idx < 10 {
            let num_out = rd(mem, array);
            let num_elm = rd(mem, array + 4);
            let list = rd(mem, array + 8);
            let pic = if list != 0 { rd(mem, list) } else { 0 };
            let (pixel, pitch, fw, rows, p0, p1) = if pic != 0 {
                (
                    rd(mem, pic + PIC_PIXEL_TYPE),
                    rd(mem, pic + PIC_PITCH),
                    rd(mem, pic + 12),
                    rd(mem, pic + PIC_FRAME_HEIGHT),
                    rd(mem, pic + PIC_PLANES),
                    rd(mem, pic + PIC_PLANES + 4),
                )
            } else {
                (0, 0, 0, 0, 0, 0)
            };
            let head: String = es.iter().take(16).map(|b| format!("{b:02x}")).collect();
            eprintln!(
                "[video] decode #{idx}: handle=0x{handle:x} pts={}:{} es=0x{es_ptr:08x}+{es_size} [{head}] array=(out={num_out},elm={num_elm},list=0x{list:08x}) pic=0x{pic:08x} pixel=0x{pixel:x} pitch={pitch} fw={fw} rows={rows} p0=0x{p0:08x} p1=0x{p1:08x} decoded={}",
                pts.0,
                pts.1,
                frame.is_some()
            );
        }
    }
    0
}

pub(crate) fn avc_stop(mem: &mut GuestMemory, ctrl: u32, array: u32) -> u32 {
    if ctrl == 0 {
        return SCE_AVCDEC_ERROR_INVALID_POINTER;
    }
    let handle = rd(mem, ctrl);
    let snapshot = {
        let mut map = decoders();
        let Some(d) = map.get_mut(&handle) else {
            return SCE_AVCDEC_ERROR_INVALID_PARAM;
        };
        let finished = d.order.pop().or_else(|| d.host.finish());
        while d.order.pop().is_some() {}
        while d.host.finish().is_some() {}
        let out = (
            d.running,
            d.width,
            d.height,
            d.pts,
            finished.or_else(|| d.last_frame.take()),
        );
        d.last_frame = None;
        d.running = false;
        if out.0 {
            RUNNING_DECODERS.fetch_sub(1, Ordering::Relaxed);
        }
        out
    };
    let (was_running, w, h, pts, frame) = snapshot;
    if array != 0 {
        wr(mem, array, 0);
        if was_running {
            write_decoded_or_black(mem, array, w, h, frame.as_ref(), pts);
        }
    }
    0
}

pub(crate) fn avc_available_size(mem: &mut GuestMemory, ctrl: u32) -> u32 {
    if ctrl == 0 {
        return SCE_AVCDEC_ERROR_INVALID_POINTER;
    }
    let handle = rd(mem, ctrl);
    decoders()
        .get(&handle)
        .map_or(SCE_AVCDEC_ERROR_INVALID_PARAM, |d| {
            picture_bytes(d.width, d.height)
        })
}

pub(crate) fn avc_delete(mem: &mut GuestMemory, ctrl: u32) -> u32 {
    if ctrl == 0 {
        return SCE_AVCDEC_ERROR_INVALID_POINTER;
    }
    let handle = rd(mem, ctrl);
    if let Some(d) = decoders().remove(&handle) {
        if d.running {
            RUNNING_DECODERS.fetch_sub(1, Ordering::Relaxed);
        }
        0
    } else {
        SCE_AVCDEC_ERROR_INVALID_PARAM
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_decoder_checks_its_arguments_and_handles() {
        let mut mem = GuestMemory::new(0x1000).unwrap();
        // Query info: 960x544, two reference frames.
        for (i, v) in [960u32, 544, 2].into_iter().enumerate() {
            mem.write_u32(0x100 + 4 * i as u32, v).unwrap();
        }
        assert_eq!(
            avc_query_mem_size(&mut mem, 0, 0x100, 0x200),
            SCE_AVCDEC_ERROR_INVALID_PARAM
        );
        assert_eq!(
            avc_query_mem_size(&mut mem, SCE_VIDEODEC_TYPE_HW_AVCDEC, 0x100, 0x200),
            0
        );
        assert_eq!(mem.read_u32(0x200), Some(0x18_0000));
        assert_eq!(
            avc_create(&mut mem, SCE_VIDEODEC_TYPE_HW_AVCDEC, 0x300, 0x100),
            0
        );
        assert_eq!(avc_available_size(&mut mem, 0x300), 960 * 544 * 3 / 2);
        assert_eq!(
            avc_available_size(&mut mem, 0),
            SCE_AVCDEC_ERROR_INVALID_POINTER
        );
        assert_eq!(avc_delete(&mut mem, 0x300), 0);
        assert_eq!(avc_delete(&mut mem, 0x300), SCE_AVCDEC_ERROR_INVALID_PARAM);
    }

    #[test]
    fn parse_annex_b_splits_three_and_four_byte_start_codes() {
        let stream = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, // SPS (type 7)
            0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, // PPS (type 8)
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, // IDR (type 5)
        ];
        let nals = parse_annex_b(&stream);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x67, 0x42, 0x00, 0x1E]);
        assert_eq!(nals[1], &[0x68, 0xCE, 0x3C, 0x80]);
        assert_eq!(nals[2], &[0x65, 0x88, 0x84, 0x21]);
    }

    #[test]
    fn write_decoded_uses_stream_size_over_decoder_max() {
        let mut mem = GuestMemory::new(0x10_0000).unwrap();
        let array = 0x1000u32;
        let list = 0x1100u32;
        let pic = 0x1200u32;
        let plane = 0x2_0000u32;

        mem.write_u32(array, 0).unwrap();
        mem.write_u32(array + 4, 1).unwrap();
        mem.write_u32(array + 8, list).unwrap();
        mem.write_u32(list, pic).unwrap();

        mem.write_u32(pic + PIC_PIXEL_TYPE, PIXEL_YUV420_PACKED_RASTER)
            .unwrap();
        // Guest initializes ring slots to max 960x544 before receiving the first 640x352 output.
        mem.write_u32(pic + PIC_PITCH, 960).unwrap();
        mem.write_u32(pic + PIC_FRAME_WIDTH, 960).unwrap();
        mem.write_u32(pic + PIC_FRAME_HEIGHT, 544).unwrap();
        mem.write_u32(pic + PIC_PLANES, plane).unwrap();

        // Guard byte right after the 640x352 NV12 buffer (337,920 bytes).
        let nv12_len = 640usize * 352 * 3 / 2;
        mem.write_u8(plane + nv12_len as u32, 0xAA).unwrap();

        // Both a pre-output black frame (from SPS size 640x352) and a decoded 640x352 frame must
        // stay within 640x352 and update all five SceAvcdecFrame dimension fields.
        write_decoded_or_black(&mut mem, array, 640, 352, None, (u32::MAX, u32::MAX));
        assert_eq!(mem.read_u32(pic + PIC_PITCH), Some(640));
        assert_eq!(mem.read_u32(pic + PIC_FRAME_WIDTH), Some(640));
        assert_eq!(mem.read_u32(pic + PIC_FRAME_HEIGHT), Some(352));
        assert_eq!(mem.read_u32(pic + PIC_HORIZONTAL), Some(640));
        assert_eq!(mem.read_u32(pic + PIC_VERTICAL), Some(352));
        assert_eq!(mem.read_u8(plane), Some(0x10));
        assert_eq!(mem.read_u8(plane + (nv12_len - 1) as u32), Some(0x80));
        assert_eq!(mem.read_u8(plane + nv12_len as u32), Some(0xAA));

        mem.write_u32(pic + PIC_PITCH, 960).unwrap();
        mem.write_u32(pic + PIC_FRAME_WIDTH, 960).unwrap();
        mem.write_u32(pic + PIC_FRAME_HEIGHT, 544).unwrap();

        let frame = DecodedFrame {
            width: 640,
            height: 352,
            y_plane: vec![0x55; 640 * 352],
            uv_plane: vec![0x99; 640 * 352 / 2],
            pts: (10, 1),
            #[cfg(any(target_os = "linux", windows, target_os = "android"))]
            gpu: None,
        };
        write_decoded_or_black(&mut mem, array, 960, 544, Some(&frame), (u32::MAX, u32::MAX));

        assert_eq!(mem.read_u32(pic + PIC_PITCH), Some(640));
        assert_eq!(mem.read_u32(pic + PIC_FRAME_WIDTH), Some(640));
        assert_eq!(mem.read_u32(pic + PIC_FRAME_HEIGHT), Some(352));
        assert_eq!(mem.read_u32(pic + PIC_HORIZONTAL), Some(640));
        assert_eq!(mem.read_u32(pic + PIC_VERTICAL), Some(352));
        assert_eq!(mem.read_u8(plane), Some(0x55));
        assert_eq!(mem.read_u8(plane + (640 * 352 - 1) as u32), Some(0x55));
        assert_eq!(mem.read_u8(plane + (640 * 352) as u32), Some(0x99));
        assert_eq!(mem.read_u8(plane + (nv12_len - 1) as u32), Some(0x99));
        assert_eq!(mem.read_u8(plane + nv12_len as u32), Some(0xAA));
    }

    #[test]
    fn avc_decode_resets_num_of_output_and_stop_clears_last_frame() {
        let mut mem = GuestMemory::new(0x1_0000).unwrap();
        let ctrl = 0x100u32;
        let au = 0x200u32;
        let array = 0x300u32;
        let list = 0x400u32;
        let pic = 0x500u32;
        let info = 0x600u32;
        mem.write_u32(info, 32).unwrap();
        mem.write_u32(info + 4, 32).unwrap();
        mem.write_u32(info + 8, 2).unwrap();
        assert_eq!(avc_create(&mut mem, SCE_VIDEODEC_TYPE_HW_AVCDEC, ctrl, info), 0);
        mem.write_u32(au, 0).unwrap();
        mem.write_u32(au + 4, 0).unwrap();
        mem.write_u32(au + AU_ES_BUF, 0).unwrap();
        mem.write_u32(au + AU_ES_SIZE, 0).unwrap();
        mem.write_u32(array, 5).unwrap();
        mem.write_u32(array + 4, 1).unwrap();
        mem.write_u32(array + 8, list).unwrap();
        mem.write_u32(list, pic).unwrap();
        mem.write_u32(pic + PIC_PIXEL_TYPE, PIXEL_YUV420_PACKED_RASTER)
            .unwrap();
        mem.write_u32(pic + PIC_PLANES, 0x2000).unwrap();

        assert_eq!(avc_decode(&mut mem, ctrl, au, array), 0);
        assert_eq!(mem.read_u32(array), Some(1));

        // Seed a stale last_frame and verify avc_stop drains it cleanly.
        {
            let handle = mem.read_u32(ctrl).unwrap();
            let mut map = decoders();
            let d = map.get_mut(&handle).unwrap();
            d.last_frame = Some(DecodedFrame {
                width: 32,
                height: 32,
                y_plane: vec![0; 32 * 32],
                uv_plane: vec![0x80; 32 * 16],
                pts: (1, 0),
                #[cfg(any(target_os = "linux", windows, target_os = "android"))]
                gpu: None,
            });
        }
        assert_eq!(avc_stop(&mut mem, ctrl, array), 0);
        assert_eq!(mem.read_u32(array), Some(1));
        {
            let handle = mem.read_u32(ctrl).unwrap();
            let map = decoders();
            assert!(map.get(&handle).unwrap().last_frame.is_none());
        }
        assert_eq!(avc_delete(&mut mem, ctrl), 0);
    }
}
