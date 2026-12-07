//! Android: the system's H.264 decoder through the NDK's `AMediaCodec` (`libmediandk.so`,
//! opened at the first movie), usually the phone's hardware decoder.
//!
//! The decoder runs in byte-buffer mode (no surface): access units go in as Annex B, as the game
//! gives them, and pictures come out in display order, in the decoder's YUV layout:
//! semi-planar (NV12, the common one) or planar (I420), with the stride, slice height and crop
//! the output format names. Each is copied into the NV12 picture DivaX hands the game. The
//! game's own timestamps are not 64-bit microseconds, so each input gets a sequence number as
//! its time and the timestamp is looked up when its picture comes out.

use super::DecodedFrame;
use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};

type Codec = *mut c_void;
type Format = *mut c_void;

#[repr(C)]
#[derive(Default)]
struct BufferInfo {
    offset: i32,
    size: i32,
    presentation_time_us: i64,
    flags: u32,
}

const BUFFER_FLAG_END_OF_STREAM: u32 = 4;
const INFO_TRY_AGAIN_LATER: isize = -1;
const INFO_OUTPUT_FORMAT_CHANGED: isize = -2;
const INFO_OUTPUT_BUFFERS_CHANGED: isize = -3;
const COLOR_YUV420_PLANAR: i32 = 19;
const COLOR_YUV420_SEMIPLANAR: i32 = 21;
/// `COLOR_FormatYUV420Flexible`: what a byte-buffer decoder is asked for; it then names the
/// layout it chose in its output format.
const COLOR_YUV420_FLEXIBLE: i32 = 0x7F42_0888;
/// How long one call waits for an input buffer or a picture.
const WAIT_US: i64 = 4_000;

struct Mc {
    create: unsafe extern "C" fn(*const c_char) -> Codec,
    configure: unsafe extern "C" fn(Codec, Format, *mut c_void, *mut c_void, u32) -> i32,
    start: unsafe extern "C" fn(Codec) -> i32,
    stop: unsafe extern "C" fn(Codec) -> i32,
    flush: unsafe extern "C" fn(Codec) -> i32,
    delete: unsafe extern "C" fn(Codec) -> i32,
    dequeue_input: unsafe extern "C" fn(Codec, i64) -> isize,
    input_buffer: unsafe extern "C" fn(Codec, usize, *mut usize) -> *mut u8,
    queue_input: unsafe extern "C" fn(Codec, usize, i64, usize, u64, u32) -> i32,
    dequeue_output: unsafe extern "C" fn(Codec, *mut BufferInfo, i64) -> isize,
    output_buffer: unsafe extern "C" fn(Codec, usize, *mut usize) -> *mut u8,
    output_format: unsafe extern "C" fn(Codec) -> Format,
    release_output: unsafe extern "C" fn(Codec, usize, bool) -> i32,
    format_new: unsafe extern "C" fn() -> Format,
    format_delete: unsafe extern "C" fn(Format) -> i32,
    set_string: unsafe extern "C" fn(Format, *const c_char, *const c_char),
    set_int: unsafe extern "C" fn(Format, *const c_char, i32),
    get_int: unsafe extern "C" fn(Format, *const c_char, *mut i32) -> bool,
}

// SAFETY: function pointers into a library that stays loaded.
unsafe impl Send for Mc {}
// SAFETY: as above.
unsafe impl Sync for Mc {}

fn mc() -> Option<&'static Mc> {
    static M: std::sync::OnceLock<Option<Mc>> = std::sync::OnceLock::new();
    M.get_or_init(|| {
        // SAFETY: dlopen/dlsym with NUL-terminated names; the library is never closed, and each
        // pointer is cast to the signature in the NDK's `media/NdkMediaCodec.h`.
        unsafe {
            let lib = libc::dlopen(c"libmediandk.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if lib.is_null() {
                return None;
            }
            let sym = |name: &CStr| {
                let p = libc::dlsym(lib, name.as_ptr());
                (!p.is_null()).then_some(p)
            };
            Some(Mc {
                create: std::mem::transmute(sym(c"AMediaCodec_createDecoderByType")?),
                configure: std::mem::transmute(sym(c"AMediaCodec_configure")?),
                start: std::mem::transmute(sym(c"AMediaCodec_start")?),
                stop: std::mem::transmute(sym(c"AMediaCodec_stop")?),
                flush: std::mem::transmute(sym(c"AMediaCodec_flush")?),
                delete: std::mem::transmute(sym(c"AMediaCodec_delete")?),
                dequeue_input: std::mem::transmute(sym(c"AMediaCodec_dequeueInputBuffer")?),
                input_buffer: std::mem::transmute(sym(c"AMediaCodec_getInputBuffer")?),
                queue_input: std::mem::transmute(sym(c"AMediaCodec_queueInputBuffer")?),
                dequeue_output: std::mem::transmute(sym(c"AMediaCodec_dequeueOutputBuffer")?),
                output_buffer: std::mem::transmute(sym(c"AMediaCodec_getOutputBuffer")?),
                output_format: std::mem::transmute(sym(c"AMediaCodec_getOutputFormat")?),
                release_output: std::mem::transmute(sym(c"AMediaCodec_releaseOutputBuffer")?),
                format_new: std::mem::transmute(sym(c"AMediaFormat_new")?),
                format_delete: std::mem::transmute(sym(c"AMediaFormat_delete")?),
                set_string: std::mem::transmute(sym(c"AMediaFormat_setString")?),
                set_int: std::mem::transmute(sym(c"AMediaFormat_setInt32")?),
                get_int: std::mem::transmute(sym(c"AMediaFormat_getInt32")?),
            })
        }
    })
    .as_ref()
}

/// The decoder's picture layout, from its output format.
#[derive(Clone, Copy, Default)]
struct Layout {
    color: i32,
    stride: usize,
    slice_height: usize,
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

pub(crate) struct HostDecoder {
    codec: Codec,
    layout: Layout,
    /// Sequence number given to the next input → the game's timestamp.
    next: i64,
    pts: HashMap<i64, (u32, u32)>,
    queue: VecDeque<DecodedFrame>,
    logged: bool,
    failed: bool,
}

// SAFETY: used only behind the `decoders()` mutex, by one thread at a time.
unsafe impl Send for HostDecoder {}

impl HostDecoder {
    /// Pictures come out in display order: the decoder reorders B-frames itself.
    pub(crate) const DISPLAY_ORDER: bool = true;

    pub(crate) fn new() -> Self {
        Self {
            codec: std::ptr::null_mut(),
            layout: Layout::default(),
            next: 0,
            pts: HashMap::new(),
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
    fn ready(&mut self) -> Option<&'static Mc> {
        if self.failed {
            return None;
        }
        let Some(m) = mc() else {
            self.failed = true;
            self.complain("no AMediaCodec (libmediandk.so)");
            return None;
        };
        if !self.codec.is_null() {
            return Some(m);
        }
        // SAFETY: NDK calls with the handles they return; the format is deleted after use.
        unsafe {
            let codec = (m.create)(c"video/avc".as_ptr());
            if codec.is_null() {
                self.failed = true;
                self.complain("no H.264 decoder on this device");
                return None;
            }
            let format = (m.format_new)();
            (m.set_string)(format, c"mime".as_ptr(), c"video/avc".as_ptr());
            // The stream's own SPS sets the real size; the Vita's limit is 1280×720.
            (m.set_int)(format, c"width".as_ptr(), 1280);
            (m.set_int)(format, c"height".as_ptr(), 720);
            (m.set_int)(format, c"color-format".as_ptr(), COLOR_YUV420_FLEXIBLE);
            // Android 11: hand each picture out as soon as it is decoded.
            (m.set_int)(format, c"low-latency".as_ptr(), 1);
            let status = (m.configure)(codec, format, std::ptr::null_mut(), std::ptr::null_mut(), 0);
            (m.format_delete)(format);
            if status != 0 || (m.start)(codec) != 0 {
                (m.delete)(codec);
                self.failed = true;
                self.complain(&format!("cannot start the H.264 decoder ({status})"));
                return None;
            }
            self.codec = codec;
        }
        Some(m)
    }

    fn read_layout(&mut self, m: &Mc) {
        // SAFETY: the codec's current output format, deleted after reading.
        unsafe {
            let f = (m.output_format)(self.codec);
            if f.is_null() {
                return;
            }
            let get = |key: &CStr| {
                let mut v = 0;
                (m.get_int)(f, key.as_ptr(), &mut v).then_some(v)
            };
            let width = get(c"width").unwrap_or(0).max(0) as usize;
            let height = get(c"height").unwrap_or(0).max(0) as usize;
            let (left, top) = (get(c"crop-left"), get(c"crop-top"));
            let (right, bottom) = (get(c"crop-right"), get(c"crop-bottom"));
            let mut l = Layout {
                color: get(c"color-format").unwrap_or(COLOR_YUV420_SEMIPLANAR),
                stride: get(c"stride").unwrap_or(width as i32).max(width as i32) as usize,
                slice_height: get(c"slice-height").unwrap_or(height as i32).max(height as i32)
                    as usize,
                left: 0,
                top: 0,
                width,
                height,
            };
            if let (Some(left), Some(top), Some(right), Some(bottom)) = (left, top, right, bottom)
                && right >= left
                && bottom >= top
            {
                l.left = left.max(0) as usize;
                l.top = top.max(0) as usize;
                l.width = (right - left + 1) as usize;
                l.height = (bottom - top + 1) as usize;
            }
            (m.format_delete)(f);
            if std::env::var_os("DIVAX_TRACE_VIDEO").is_some() {
                eprintln!(
                    "[video] MediaCodec output: color {:#x}, {}x{} at ({}, {}), stride {}, slice height {}",
                    l.color, l.width, l.height, l.left, l.top, l.stride, l.slice_height
                );
            }
            self.layout = l;
        }
    }

    /// Hand the picture in output buffer `index` (`size` bytes at `data`) to the queue as NV12.
    fn take(&mut self, data: *const u8, size: usize, pts: (u32, u32)) {
        let l = self.layout;
        let (w, h) = (l.width & !1, l.height & !1);
        let luma = l.stride * l.slice_height;
        let planar = l.color == COLOR_YUV420_PLANAR;
        let chroma_stride = if planar { l.stride / 2 } else { l.stride };
        if w == 0 || h == 0 {
            self.complain("a picture with no size");
            return;
        }
        // One past the last byte read: of the luma rows, and of the chroma rows.
        let luma_end = (l.top + h - 1) * l.stride + l.left + w;
        let chroma_row = l.top / 2 + h / 2 - 1;
        let chroma_end = if planar {
            luma + chroma_stride * l.slice_height / 2 + chroma_row * chroma_stride + l.left / 2 + w / 2
        } else {
            luma + chroma_row * chroma_stride + (l.left & !1) + w
        };
        if size < luma_end.max(chroma_end) {
            self.complain(&format!(
                "a picture smaller than its layout ({size} B, color {:#x})",
                l.color
            ));
            return;
        }
        if !matches!(l.color, COLOR_YUV420_PLANAR | COLOR_YUV420_SEMIPLANAR | COLOR_YUV420_FLEXIBLE)
            && !self.logged
        {
            self.logged = true;
            eprintln!("[video] decoder color format {:#x} read as NV12", l.color);
        }
        // SAFETY: `size` bytes at `data` belong to the output buffer until it is released; every
        // read below stays inside the planes the layout describes, checked against `size`.
        let bytes = unsafe { std::slice::from_raw_parts(data, size) };
        let mut y_plane = Vec::with_capacity(w * h);
        for y in 0..h {
            let at = (l.top + y) * l.stride + l.left;
            y_plane.extend_from_slice(&bytes[at..at + w]);
        }
        let mut uv_plane = Vec::with_capacity(w * h / 2);
        for y in 0..h / 2 {
            let row = l.top / 2 + y;
            if planar {
                let u = luma + row * chroma_stride + l.left / 2;
                let v = luma + chroma_stride * l.slice_height / 2 + row * chroma_stride + l.left / 2;
                for x in 0..w / 2 {
                    uv_plane.push(bytes[u + x]);
                    uv_plane.push(bytes[v + x]);
                }
            } else {
                let at = luma + row * chroma_stride + (l.left & !1);
                uv_plane.extend_from_slice(&bytes[at..at + w]);
            }
        }
        self.queue.push_back(DecodedFrame {
            width: w as u32,
            height: h as u32,
            y_plane,
            uv_plane,
            pts,
        });
    }

    /// Take every picture the decoder has ready; wait `wait_us` for the first one.
    fn drain(&mut self, m: &Mc, mut wait_us: i64) -> bool {
        let mut ended = false;
        loop {
            let mut info = BufferInfo::default();
            // SAFETY: an open codec and an info struct to fill.
            let index = unsafe { (m.dequeue_output)(self.codec, &mut info, wait_us) };
            wait_us = 0;
            match index {
                INFO_TRY_AGAIN_LATER => return ended,
                INFO_OUTPUT_FORMAT_CHANGED => self.read_layout(m),
                INFO_OUTPUT_BUFFERS_CHANGED => {}
                i if i >= 0 => {
                    let i = i as usize;
                    if info.size > 0 {
                        if self.layout.width == 0 {
                            self.read_layout(m);
                        }
                        let mut cap = 0;
                        // SAFETY: a buffer the codec just handed out, released below.
                        let data = unsafe { (m.output_buffer)(self.codec, i, &mut cap) };
                        let pts = self
                            .pts
                            .remove(&info.presentation_time_us)
                            .unwrap_or((u32::MAX, u32::MAX));
                        if !data.is_null() {
                            let end = (info.offset.max(0) as usize + info.size as usize).min(cap);
                            // SAFETY: `offset` is inside the buffer the codec handed out.
                            let start = unsafe { data.add(info.offset.max(0) as usize) };
                            self.take(start, end.saturating_sub(info.offset.max(0) as usize), pts);
                        }
                    }
                    // SAFETY: returns the buffer to the codec once.
                    unsafe { (m.release_output)(self.codec, i, false) };
                    if info.flags & BUFFER_FLAG_END_OF_STREAM != 0 {
                        ended = true;
                        return ended;
                    }
                }
                _ => return ended,
            }
        }
    }

    pub(crate) fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<DecodedFrame> {
        let m = self.ready()?;
        if !es.is_empty() {
            // SAFETY: an open codec; the input buffer is ours from dequeue to queue, and holds at
            // least `cap` bytes.
            unsafe {
                let index = (m.dequeue_input)(self.codec, WAIT_US * 4);
                if index >= 0 {
                    let mut cap = 0;
                    let buf = (m.input_buffer)(self.codec, index as usize, &mut cap);
                    if !buf.is_null() && cap >= es.len() {
                        std::ptr::copy_nonoverlapping(es.as_ptr(), buf, es.len());
                        let time = self.next;
                        self.next += 1;
                        self.pts.insert(time, pts);
                        (m.queue_input)(self.codec, index as usize, 0, es.len(), time as u64, 0);
                    } else {
                        (m.queue_input)(self.codec, index as usize, 0, 0, 0, 0);
                        self.complain(&format!("access unit of {} B does not fit ({cap} B)", es.len()));
                    }
                } else if !self.logged {
                    eprintln!("[video] the decoder took no input ({index})");
                }
            }
            let wait = if self.queue.is_empty() { WAIT_US } else { 0 };
            self.drain(m, wait);
        }
        self.queue.pop_front()
    }

    pub(crate) fn finish(&mut self) -> Option<DecodedFrame> {
        if !self.codec.is_null()
            && let Some(m) = mc()
        {
            // Drain what is held back, then start fresh for the next movie.
            // SAFETY: an open codec; an empty input buffer marked end-of-stream.
            unsafe {
                let index = (m.dequeue_input)(self.codec, WAIT_US * 4);
                if index >= 0 {
                    (m.queue_input)(self.codec, index as usize, 0, 0, 0, BUFFER_FLAG_END_OF_STREAM);
                    for _ in 0..50 {
                        if self.drain(m, WAIT_US) {
                            break;
                        }
                    }
                }
                (m.flush)(self.codec);
            }
            self.pts.clear();
        }
        self.queue.pop_front()
    }
}

impl Drop for HostDecoder {
    fn drop(&mut self) {
        if self.codec.is_null() {
            return;
        }
        if let Some(m) = mc() {
            // SAFETY: an open codec, stopped and deleted once.
            unsafe {
                (m.stop)(self.codec);
                (m.delete)(self.codec);
            }
        }
    }
}
