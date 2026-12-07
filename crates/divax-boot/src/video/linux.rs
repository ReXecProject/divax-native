//! Linux: FFmpeg's H.264 decoder (libavcodec), loaded when the first movie starts (`dlopen`).
//!
//! DivaX's AppImage carries a libavcodec built with only the H.264 decoder (LGPL), in its
//! `lib` folder; `DIVAX_FFMPEG_DIR` names another folder, and the system's FFmpeg is the last
//! resort. Without any, movies show black, as before.
//!
//! The decoder runs in low-delay mode: each access unit gives its picture back at once, in
//! decode order, as VideoToolbox does on macOS, and `avc_order` puts them in display order.
//! Only the stable head of FFmpeg's structures is touched (`AVPacket.data`, `AVFrame.data`,
//! `linesize`, `width`, `height`, `format`), laid out the same from FFmpeg 4 to 7.

use super::DecodedFrame;
use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::PathBuf;

const AV_CODEC_ID_H264: c_int = 27;
const AV_PIX_FMT_YUV420P: c_int = 0;
const AV_PIX_FMT_YUVJ420P: c_int = 12;
/// `AVERROR(EAGAIN)`: no picture yet.
const EAGAIN: c_int = -11;

// Offsets in FFmpeg's structures (64-bit).
const PACKET_PTS: usize = 8;
const PACKET_DATA: usize = 24;
const FRAME_LINESIZE: usize = 64;
const FRAME_WIDTH: usize = 104;
const FRAME_HEIGHT: usize = 108;
const FRAME_FORMAT: usize = 116;

struct Av {
    find_decoder: unsafe extern "C" fn(c_int) -> *const c_void,
    alloc_context: unsafe extern "C" fn(*const c_void) -> *mut c_void,
    open: unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> c_int,
    free_context: unsafe extern "C" fn(*mut *mut c_void),
    send_packet: unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int,
    receive_frame: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    flush: unsafe extern "C" fn(*mut c_void),
    packet_alloc: unsafe extern "C" fn() -> *mut c_void,
    packet_free: unsafe extern "C" fn(*mut *mut c_void),
    new_packet: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    packet_unref: unsafe extern "C" fn(*mut c_void),
    frame_alloc: unsafe extern "C" fn() -> *mut c_void,
    frame_free: unsafe extern "C" fn(*mut *mut c_void),
    frame_unref: unsafe extern "C" fn(*mut c_void),
    opt_set: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, c_int) -> c_int,
}

// SAFETY: function pointers into libraries that stay loaded.
unsafe impl Send for Av {}
// SAFETY: as above.
unsafe impl Sync for Av {}

/// Folders to look for DivaX's own FFmpeg in.
fn folders() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = std::env::var_os("DIVAX_FFMPEG_DIR") {
        dirs.push(PathBuf::from(d));
    }
    // The AppImage's own libraries (set by its launcher), then next to the program.
    if let Some(d) = std::env::var_os("DIVAX_LIB_DIR") {
        dirs.push(PathBuf::from(d));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin) = exe.parent()
    {
        dirs.push(bin.join("lib"));
        dirs.push(bin.join("../lib"));
    }
    dirs
}

/// Load the first library of `names` found in `folders`, else by name from the system.
fn load(folders: &[PathBuf], names: &[&str]) -> Option<*mut c_void> {
    let tries = folders
        .iter()
        .flat_map(|d| names.iter().map(move |n| d.join(n).display().to_string()))
        .chain(names.iter().map(|n| n.to_string()));
    for path in tries {
        let Ok(c) = CString::new(path) else { continue };
        // SAFETY: a NUL-terminated path; the library is never closed.
        let handle = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
        if !handle.is_null() {
            return Some(handle);
        }
    }
    None
}

fn av() -> Option<&'static Av> {
    static AV: std::sync::OnceLock<Option<Av>> = std::sync::OnceLock::new();
    AV.get_or_init(|| {
        let dirs = folders();
        // libavutil first: libavcodec needs the matching one, found the same way.
        let util = load(
            &dirs,
            &["libavutil.so.59", "libavutil.so.58", "libavutil.so.57", "libavutil.so.56"],
        )?;
        let codec = load(
            &dirs,
            &["libavcodec.so.61", "libavcodec.so.60", "libavcodec.so.59", "libavcodec.so.58"],
        )?;
        // SAFETY: dlsym on loaded libraries; each pointer is cast to FFmpeg's documented
        // signature for that function.
        unsafe {
            let sym = |lib: *mut c_void, name: &CStr| {
                let p = libc::dlsym(lib, name.as_ptr());
                (!p.is_null()).then_some(p)
            };
            Some(Av {
                find_decoder: symbol(sym(codec, c"avcodec_find_decoder")?),
                alloc_context: symbol(sym(codec, c"avcodec_alloc_context3")?),
                open: symbol(sym(codec, c"avcodec_open2")?),
                free_context: symbol(sym(codec, c"avcodec_free_context")?),
                send_packet: symbol(sym(codec, c"avcodec_send_packet")?),
                receive_frame: symbol(sym(codec, c"avcodec_receive_frame")?),
                flush: symbol(sym(codec, c"avcodec_flush_buffers")?),
                packet_alloc: symbol(sym(codec, c"av_packet_alloc")?),
                packet_free: symbol(sym(codec, c"av_packet_free")?),
                new_packet: symbol(sym(codec, c"av_new_packet")?),
                packet_unref: symbol(sym(codec, c"av_packet_unref")?),
                frame_alloc: symbol(sym(util, c"av_frame_alloc")?),
                frame_free: symbol(sym(util, c"av_frame_free")?),
                frame_unref: symbol(sym(util, c"av_frame_unref")?),
                opt_set: symbol(sym(util, c"av_opt_set")?),
            })
        }
    })
    .as_ref()
}

pub(crate) struct HostDecoder {
    context: *mut c_void,
    packet: *mut c_void,
    frame: *mut c_void,
    /// Pictures decoded and not handed out yet.
    queue: VecDeque<DecodedFrame>,
    logged: bool,
    failed: bool,
}

// SAFETY: used only behind the `decoders()` mutex, by one thread at a time.
unsafe impl Send for HostDecoder {}

impl HostDecoder {
    /// Pictures come out in display order: FFmpeg reorders B-frames itself.
    pub(crate) const DISPLAY_ORDER: bool = true;

    pub(crate) fn new() -> Self {
        Self {
            context: std::ptr::null_mut(),
            packet: std::ptr::null_mut(),
            frame: std::ptr::null_mut(),
            queue: VecDeque::new(),
            logged: false,
            failed: false,
        }
    }

    fn complain(&mut self, what: &str) {
        if !self.logged {
            self.logged = true;
            eprintln!("[video] {what}; movies will be black");
        }
    }

    /// Open the decoder on first use.
    fn ready(&mut self) -> Option<&'static Av> {
        if self.failed {
            return None;
        }
        let Some(av) = av() else {
            self.failed = true;
            self.complain("no FFmpeg (libavcodec) found");
            return None;
        };
        if !self.context.is_null() {
            return Some(av);
        }
        // SAFETY: FFmpeg's allocation and open calls with the pointers they hand back.
        unsafe {
            let codec = (av.find_decoder)(AV_CODEC_ID_H264);
            if codec.is_null() {
                self.failed = true;
                self.complain("this FFmpeg has no H.264 decoder");
                return None;
            }
            self.context = (av.alloc_context)(codec);
            if self.context.is_null() {
                self.failed = true;
                return None;
            }
            // FFmpeg puts pictures in display order itself (from the stream's order counts), one
            // behind for the game's I P B streams. Split over two threads by slices, which adds no
            // delay (frame threads would).
            (av.opt_set)(self.context, c"thread_type".as_ptr(), c"slice".as_ptr(), 0);
            (av.opt_set)(self.context, c"threads".as_ptr(), c"2".as_ptr(), 0);
            if (av.open)(self.context, codec, std::ptr::null_mut()) < 0 {
                (av.free_context)(&mut self.context);
                self.failed = true;
                self.complain("cannot open the H.264 decoder");
                return None;
            }
            self.packet = (av.packet_alloc)();
            self.frame = (av.frame_alloc)();
        }
        (!self.packet.is_null() && !self.frame.is_null()).then_some(av)
    }

    pub(crate) fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<DecodedFrame> {
        let av = self.ready()?;
        if !es.is_empty() {
            // SAFETY: the packet is ours; `av_new_packet` gives it `es.len()` writable bytes
            // (plus padding) at `data`, which is where the stream is copied.
            unsafe {
                if (av.new_packet)(self.packet, es.len() as c_int) == 0 {
                    let data = *self.packet.cast::<u8>().add(PACKET_DATA).cast::<*mut u8>();
                    std::ptr::copy_nonoverlapping(es.as_ptr(), data, es.len());
                    *self.packet.cast::<u8>().add(PACKET_PTS).cast::<i64>() =
                        (i64::from(pts.0) << 32) | i64::from(pts.1);
                    let status = (av.send_packet)(self.context, self.packet);
                    (av.packet_unref)(self.packet);
                    if status < 0 && status != EAGAIN && !self.logged {
                        self.logged = true;
                        eprintln!("[video] H.264 decode error {status} (es={} B)", es.len());
                    }
                }
            }
            self.receive(av, pts);
        }
        self.queue.pop_front()
    }

    /// Take every picture the decoder has ready, tagged with `pts`.
    fn receive(&mut self, av: &Av, pts: (u32, u32)) {
        // SAFETY: the frame is ours; once received, its planes hold `height` rows of `linesize`
        // bytes (the chroma planes half of each), valid until `av_frame_unref`.
        unsafe {
            while (av.receive_frame)(self.context, self.frame) == 0 {
                let f = self.frame.cast::<u8>();
                let planes = f.cast::<*const u8>();
                let lines = f.add(FRAME_LINESIZE).cast::<c_int>();
                let width = *f.add(FRAME_WIDTH).cast::<c_int>() as usize;
                let height = *f.add(FRAME_HEIGHT).cast::<c_int>() as usize;
                let format = *f.add(FRAME_FORMAT).cast::<c_int>();
                let strides = [*lines, *lines.add(1), *lines.add(2)];
                let ok = matches!(format, AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P)
                    && width > 0
                    && height > 0
                    && strides[0] as usize >= width
                    && strides[1] as usize >= width / 2
                    && strides[2] as usize >= width / 2;
                if !ok {
                    self.complain(&format!("unexpected picture format {format}"));
                } else {
                    let row = |plane: usize, y: usize, len: usize| {
                        std::slice::from_raw_parts(
                            (*planes.add(plane)).add(y * strides[plane] as usize),
                            len,
                        )
                    };
                    let mut y_plane = Vec::with_capacity(width * height);
                    for y in 0..height {
                        y_plane.extend_from_slice(row(0, y, width));
                    }
                    // NV12, as VideoToolbox gives: U and V interleaved.
                    let (cw, ch) = (width / 2, height / 2);
                    let mut uv_plane = Vec::with_capacity(width * ch);
                    for y in 0..ch {
                        let (u, v) = (row(1, y, cw), row(2, y, cw));
                        for x in 0..cw {
                            uv_plane.push(u[x]);
                            uv_plane.push(v[x]);
                        }
                        if width % 2 == 1 {
                            uv_plane.extend_from_slice(&[128, 128]);
                        }
                    }
                    self.queue.push_back(DecodedFrame {
                        width: width as u32,
                        height: height as u32,
                        y_plane,
                        uv_plane,
                        pts,
                    });
                }
                (av.frame_unref)(self.frame);
            }
        }
    }

    pub(crate) fn finish(&mut self) -> Option<DecodedFrame> {
        if !self.context.is_null()
            && let Some(av) = av()
        {
            // Drain what is held back, then start fresh for the next movie.
            // SAFETY: a null packet asks the open decoder to drain.
            unsafe { (av.send_packet)(self.context, std::ptr::null()) };
            self.receive(av, (u32::MAX, u32::MAX));
            // SAFETY: an open decoder.
            unsafe { (av.flush)(self.context) };
        }
        self.queue.pop_front()
    }
}

impl Drop for HostDecoder {
    fn drop(&mut self) {
        let Some(av) = av() else { return };
        // SAFETY: each was allocated by FFmpeg and is freed once.
        unsafe {
            if !self.frame.is_null() {
                (av.frame_free)(&mut self.frame);
            }
            if !self.packet.is_null() {
                (av.packet_free)(&mut self.packet);
            }
            if !self.context.is_null() {
                (av.free_context)(&mut self.context);
            }
        }
    }
}

/// A loaded symbol's address as the function pointer type it has.
///
/// # Safety
/// `F` must be the symbol's real signature.
unsafe fn symbol<F: Copy>(p: *mut libc::c_void) -> F {
    assert_eq!(size_of::<F>(), size_of::<*mut libc::c_void>());
    // SAFETY: same size; the caller vouches for the type.
    unsafe { std::mem::transmute_copy(&p) }
}
