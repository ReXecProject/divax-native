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
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::path::PathBuf;

const AV_CODEC_ID_H264: c_int = 27;
const AV_PIX_FMT_YUV420P: c_int = 0;
const AV_PIX_FMT_YUVJ420P: c_int = 12;
const AV_PIX_FMT_NV12: c_int = 23;
/// Quick Sync's hardware pixel format (FFmpeg 7's `AV_PIX_FMT_QSV`).
const AV_PIX_FMT_QSV: c_int = 114;
/// `AV_HWDEVICE_TYPE_QSV`.
const AV_HWDEVICE_TYPE_QSV: c_int = 5;
/// `AV_PIX_FMT_VAAPI` and `AV_HWDEVICE_TYPE_VAAPI` (FFmpeg builds that keep the decoder).
const AV_PIX_FMT_VAAPI: c_int = 44;
const AV_HWDEVICE_TYPE_VAAPI: c_int = 3;
/// `AVCodecContext` fields (FFmpeg 7 / libavcodec 61, the only major this table is for).
const HW_DEVICE_CTX: usize = 560;
const GET_FORMAT: usize = 192;
/// FFmpeg 7 (libavcodec 61): the only major whose hardware decoder this table is checked for.
const HW_MAJOR: c_uint = 61;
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
    /// The hardware H.264 path (VA-API), when this FFmpeg has it and the GPU can take it.
    hw: Option<Hw>,
}

/// FFmpeg's hardware-decode entry points.
struct Hw {
    find_decoder: unsafe extern "C" fn(c_int) -> *const c_void,
    get_hw_config:
        unsafe extern "C" fn(*const c_void, c_int) -> *const HwConfig,
    device_create:
        unsafe extern "C" fn(*mut *mut c_void, c_int, *const c_char, *mut c_void, c_int) -> c_int,
    transfer: unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int,
}

/// `AVCodecHWConfig`: has every field this reads.
#[repr(C)]
struct HwConfig {
    pix_fmt: c_int,
    methods: c_int,
    device_type: c_int,
}

/// The hardware pixel format the open decoder was asked for (`get_format`'s answer).
static HW_PIX: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);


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
    // The AppImage's own libraries (set by its launcher), then next to the program. A
    // `ffmpeg-hw` folder beside them holds a build with GPU decoding: it comes first, and a
    // machine whose system cannot load it falls back to the software pair.
    if let Some(d) = std::env::var_os("DIVAX_LIB_DIR") {
        let d = PathBuf::from(d);
        dirs.push(d.join("ffmpeg-hw"));
        dirs.push(d);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin) = exe.parent()
    {
        dirs.push(bin.join("lib/ffmpeg-hw"));
        dirs.push(bin.join("lib"));
        dirs.push(bin.join("../lib/ffmpeg-hw"));
        dirs.push(bin.join("../lib"));
    }
    dirs
}

const UTIL_NAMES: &[&str] = &[
    "libavutil.so.59",
    "libavutil.so.58",
    "libavutil.so.57",
    "libavutil.so.56",
];
const CODEC_NAMES: &[&str] = &[
    "libavcodec.so.61",
    "libavcodec.so.60",
    "libavcodec.so.59",
    "libavcodec.so.58",
];

/// Load `libavutil` and `libavcodec` as a matching pair.
fn load_pair(folders: &[PathBuf]) -> Option<(*mut c_void, *mut c_void)> {
    let util = load(folders, UTIL_NAMES)?;
    let codec = load(folders, CODEC_NAMES)?;
    Some((util, codec))
}

/// Whether the FFmpeg in `folder` (the system's when `None`) decodes H.264 on the GPU, without
/// leaving it loaded: DivaX's bundled libavcodec is software-only, so a hardware build in
/// `DIVAX_FFMPEG_DIR` (or the program's `lib`) is preferred over it.
fn has_hw_decoder(folder: Option<&PathBuf>) -> bool {
    let at = |names: &[&str]| -> Option<*mut c_void> {
        match folder {
            Some(dir) => names
                .iter()
                .find_map(|n| open_library(&dir.join(n).display().to_string())),
            None => load(&[], names),
        }
    };
    let (Some(util), Some(codec)) = (at(UTIL_NAMES), at(CODEC_NAMES)) else {
        return false;
    };
    // SAFETY: symbols of the libraries just loaded; both are closed again below.
    let ok = unsafe {
        let version = libc::dlsym(codec, c"avcodec_version".as_ptr());
        let find = libc::dlsym(codec, c"avcodec_find_decoder".as_ptr());
        let configs = libc::dlsym(codec, c"avcodec_get_hw_config".as_ptr());
        if version.is_null() || find.is_null() || configs.is_null() {
            false
        } else {
            let version: unsafe extern "C" fn() -> c_uint = symbol(version);
            let find: unsafe extern "C" fn(c_int) -> *const c_void = symbol(find);
            let configs: unsafe extern "C" fn(*const c_void, c_int) -> *const HwConfig =
                symbol(configs);
            version() >> 16 == HW_MAJOR && hw_backend_of(find, configs).is_some()
        }
    };
    // SAFETY: handles from `dlopen`, closed once.
    unsafe {
        libc::dlclose(codec);
        libc::dlclose(util);
    }
    ok
}

/// The H.264 decoder's first hardware backend (VA-API, then Quick Sync): the device type and
/// the pixel format it produces.
fn hw_backend_of(
    find_decoder: unsafe extern "C" fn(c_int) -> *const c_void,
    get_hw_config: unsafe extern "C" fn(*const c_void, c_int) -> *const HwConfig,
) -> Option<(c_int, c_int)> {
    // SAFETY: FFmpeg's decoder and its hardware configurations.
    unsafe {
        let codec = find_decoder(AV_CODEC_ID_H264);
        if codec.is_null() {
            return None;
        }
        let mut vaapi = None;
        let mut qsv = None;
        let mut at = 0;
        while let Some(config) = get_hw_config(codec, at).as_ref() {
            match config.device_type {
                AV_HWDEVICE_TYPE_VAAPI => vaapi = Some((config.device_type, config.pix_fmt)),
                AV_HWDEVICE_TYPE_QSV => qsv = Some((config.device_type, config.pix_fmt)),
                _ => {}
            }
            at += 1;
        }
        vaapi.or(qsv)
    }
}

/// `dlopen` one path, visible only to this handle (probing must not leave it loaded).
fn open_library(path: &str) -> Option<*mut c_void> {
    let c = CString::new(path).ok()?;
    // SAFETY: a NUL-terminated path; the probe closes the handle again.
    let handle = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    (!handle.is_null()).then_some(handle)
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
        // Hardware decode needs an FFmpeg with VA-API/Quick Sync H.264, which DivaX's own
        // libavcodec build leaves out: a build in `DIVAX_FFMPEG_DIR` (or the program's `lib`)
        // comes first, then the system's, then the usual search.
        let want_hw =
            std::env::var_os("DIVAX_HW_VIDEO").is_none_or(|v| v != "0");
        let mut source: Option<Option<PathBuf>> = None;
        if want_hw {
            for dir in &dirs {
                if has_hw_decoder(Some(dir)) {
                    source = Some(Some(dir.clone()));
                    break;
                }
            }
            if source.is_none() && has_hw_decoder(None) {
                source = Some(None);
            }
        }
        let (util, codec) = match &source {
            Some(Some(dir)) => load_pair(std::slice::from_ref(dir)).or_else(|| load_pair(&dirs))?,
            Some(None) => load_pair(&[]).or_else(|| load_pair(&dirs))?,
            None => load_pair(&dirs)?,
        };
        let want_hw = source.is_some();
        // SAFETY: dlsym on loaded libraries; each pointer is cast to FFmpeg's documented
        // signature for that function.
        unsafe {
            let sym = |lib: *mut c_void, name: &CStr| {
                let p = libc::dlsym(lib, name.as_ptr());
                (!p.is_null()).then_some(p)
            };
            let version: unsafe extern "C" fn() -> c_uint =
                symbol(sym(codec, c"avcodec_version")?);
            let hw = if want_hw && version() >> 16 == HW_MAJOR {
                Some(Hw {
                    find_decoder: symbol(sym(codec, c"avcodec_find_decoder")?),
                    get_hw_config: symbol(sym(codec, c"avcodec_get_hw_config")?),
                    device_create: symbol(sym(util, c"av_hwdevice_ctx_create")?),
                    transfer: symbol(sym(util, c"av_hwframe_transfer_data")?),
                })
            } else {
                None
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
                hw,
            })
        }
    })
    .as_ref()
}

pub(crate) struct HostDecoder {
    context: *mut c_void,
    packet: *mut c_void,
    frame: *mut c_void,
    /// Decoding H.264 on the GPU (Intel Quick Sync).
    hardware: bool,
    /// A software frame to land hardware (Quick Sync) pictures in.
    sw: *mut c_void,
    /// The hardware decoder produced nothing useful: keep to the CPU one.
    force_software: bool,
    /// The hardware backend's name, for the log line.
    backend: &'static str,
    /// A picture came out of the open decoder.
    decoded_any: bool,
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
            hardware: false,
            sw: std::ptr::null_mut(),
            force_software: false,
            backend: "CPU",
            decoded_any: false,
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
            // The GPU first: the hardware device comes up, then `get_format` asks the H.264
            // decoder for the GPU's frames (DivaX's own libavcodec has no hardware acceleration;
            // the loader picks a build that has one).
            let mut device: *mut c_void = std::ptr::null_mut();
            let mut hardware = false;
            if let (false, Some(hw)) = (self.force_software, &av.hw)
                && let Some((kind, pix)) = hw_backend_of(hw.find_decoder, hw.get_hw_config)
            {
                    let made = (hw.device_create)(
                        &mut device,
                        kind,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        0,
                    ) >= 0
                        && !device.is_null();
                if made {
                    hardware = true;
                    HW_PIX.store(pix, std::sync::atomic::Ordering::Relaxed);
                    self.backend = if kind == AV_HWDEVICE_TYPE_VAAPI {
                        "VA-API (GPU)"
                    } else {
                        "Intel Quick Sync (GPU)"
                    };
                }
            }
            // The decoder is the ordinary H.264 one: the hardware device and `get_format` make
            // it decode through the GPU's hardware acceleration.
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
            if hardware {
                // `AVCodecContext::hw_device_ctx` takes the reference; `get_format` picks the
                // hardware pixel format when the decoder offers it.
                *self
                    .context
                    .cast::<u8>()
                    .add(HW_DEVICE_CTX)
                    .cast::<*mut c_void>() = device;
                *self.context.cast::<u8>().add(GET_FORMAT).cast::<usize>() =
                    pick_hw_format as *const () as usize;
            }
            // FFmpeg puts pictures in display order itself (from the stream's order counts), one
            // behind for the game's I P B streams. Split over two threads by slices, which adds no
            // delay (frame threads would).
            (av.opt_set)(self.context, c"thread_type".as_ptr(), c"slice".as_ptr(), 0);
            (av.opt_set)(self.context, c"threads".as_ptr(), c"2".as_ptr(), 0);
            let mut opened = (av.open)(self.context, codec, std::ptr::null_mut()) >= 0;
            if !opened && hardware {
                // The GPU would not take the stream: software, as before.
                (av.free_context)(&mut self.context);
                let soft = (av.find_decoder)(AV_CODEC_ID_H264);
                if soft.is_null() {
                    self.failed = true;
                    self.complain("this FFmpeg has no H.264 decoder");
                    return None;
                }
                self.context = (av.alloc_context)(soft);
                if self.context.is_null() {
                    self.failed = true;
                    return None;
                }
                (av.opt_set)(self.context, c"thread_type".as_ptr(), c"slice".as_ptr(), 0);
                (av.opt_set)(self.context, c"threads".as_ptr(), c"2".as_ptr(), 0);
                opened = (av.open)(self.context, soft, std::ptr::null_mut()) >= 0;
                hardware = false;
                self.complain("the GPU would not decode H.264; using the CPU decoder");
            }
            if !opened {
                (av.free_context)(&mut self.context);
                self.failed = true;
                self.complain("cannot open the H.264 decoder");
                return None;
            }
            self.hardware = hardware;
            eprintln!(
                "[video] H.264 decoder: {}",
                if hardware { self.backend } else { "CPU" }
            );
            self.packet = (av.packet_alloc)();
            self.frame = (av.frame_alloc)();
        }
        (!self.packet.is_null() && !self.frame.is_null()).then_some(av)
    }

    pub(crate) fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<DecodedFrame> {
        let av = self.ready()?;
        if !es.is_empty() {
            let mut status = self.send(av, es, pts);
            // Quick Sync refuses some streams before producing anything: go back to the CPU
            // decoder and give it the same access unit.
            if status < 0 && status != EAGAIN && self.hardware && !self.decoded_any {
                eprintln!("[video] the GPU decoder refused this stream ({status}); using the CPU");
                self.restart(av);
                if self.ready().is_some() {
                    status = self.send(av, es, pts);
                }
            }
            if status < 0 && status != EAGAIN && !self.logged {
                self.logged = true;
                eprintln!("[video] H.264 decode error {status} (es={} B)", es.len());
            }
            self.receive(av, pts);
        }
        self.queue.pop_front()
    }

    /// Hand one access unit to the open decoder.
    fn send(&mut self, av: &Av, es: &[u8], pts: (u32, u32)) -> c_int {
        // SAFETY: the packet is ours; `av_new_packet` gives it `es.len()` writable bytes
        // (plus padding) at `data`, which is where the stream is copied.
        unsafe {
            if (av.new_packet)(self.packet, es.len() as c_int) != 0 {
                return EAGAIN;
            }
            let data = *self.packet.cast::<u8>().add(PACKET_DATA).cast::<*mut u8>();
            std::ptr::copy_nonoverlapping(es.as_ptr(), data, es.len());
            *self.packet.cast::<u8>().add(PACKET_PTS).cast::<i64>() =
                (i64::from(pts.0) << 32) | i64::from(pts.1);
            let status = (av.send_packet)(self.context, self.packet);
            (av.packet_unref)(self.packet);
            status
        }
    }

    /// Close the decoder's objects so `ready` can open it again (software this time).
    fn restart(&mut self, av: &Av) {
        // SAFETY: each was allocated by FFmpeg and is freed once.
        unsafe {
            if !self.sw.is_null() {
                (av.frame_free)(&mut self.sw);
            }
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
        self.force_software = true;
        self.hardware = false;
        self.decoded_any = false;
        self.logged = false;
        self.queue.clear();
    }

    /// Take every picture the decoder has ready, tagged with `pts`.
    fn receive(&mut self, av: &Av, pts: (u32, u32)) {
        // SAFETY: the frame is ours; once received, its planes hold `height` rows of `linesize`
        // bytes (the chroma planes half of each), valid until `av_frame_unref`.
        unsafe {
            while (av.receive_frame)(self.context, self.frame) == 0 {
                let mut f = self.frame.cast::<u8>();
                let mut format = *f.add(FRAME_FORMAT).cast::<c_int>();
                // A hardware picture: land its pixels in a software (NV12) frame first.
                if (format == AV_PIX_FMT_QSV || format == AV_PIX_FMT_VAAPI)
                    && let Some(hw) = &av.hw
                {
                    if self.sw.is_null() {
                        self.sw = (av.frame_alloc)();
                    }
                    if !self.sw.is_null() {
                        (av.frame_unref)(self.sw);
                        if (hw.transfer)(self.sw, self.frame, 0) >= 0 {
                            f = self.sw.cast::<u8>();
                            format = *f.add(FRAME_FORMAT).cast::<c_int>();
                        } else {
                            self.complain("cannot read the GPU-decoded picture");
                            (av.frame_unref)(self.frame);
                            continue;
                        }
                    }
                }
                let planes = f.cast::<*const u8>();
                let lines = f.add(FRAME_LINESIZE).cast::<c_int>();
                let width = *f.add(FRAME_WIDTH).cast::<c_int>() as usize;
                let height = *f.add(FRAME_HEIGHT).cast::<c_int>() as usize;
                let strides = [*lines, *lines.add(1), *lines.add(2)];
                let ok = match format {
                    AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P => {
                        width > 0
                            && height > 0
                            && strides[0] as usize >= width
                            && strides[1] as usize >= width / 2
                            && strides[2] as usize >= width / 2
                    }
                    AV_PIX_FMT_NV12 => {
                        width > 0
                            && height > 0
                            && width.is_multiple_of(2)
                            && strides[0] as usize >= width
                            && strides[1] as usize >= width
                    }
                    _ => false,
                };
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
                    if format == AV_PIX_FMT_NV12 {
                        // The GPU's frames already come interleaved: a row is 2 × cw bytes.
                        for y in 0..ch {
                            uv_plane.extend_from_slice(row(1, y, width));
                        }
                    } else {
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
                    }
                    self.decoded_any = true;
                    self.queue.push_back(DecodedFrame {
                        width: width as u32,
                        height: height as u32,
                        y_plane,
                        uv_plane,
                        pts,
                    });
                }
                if !self.sw.is_null() {
                    (av.frame_unref)(self.sw);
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
        self.restart(av);
    }
}

/// `AVCodecContext::get_format`: the GPU's pixel format when the decoder offers it, else the
/// first one (software).
unsafe extern "C" fn pick_hw_format(_context: *mut c_void, formats: *const c_int) -> c_int {
    if formats.is_null() {
        return -1;
    }
    // SAFETY: the decoder hands a list ending in AV_PIX_FMT_NONE (-1).
    unsafe {
        let mut at = formats;
        let wanted = HW_PIX.load(std::sync::atomic::Ordering::Relaxed);
        while *at != -1 {
            if wanted != 0 && *at == wanted {
                return wanted;
            }
            at = at.add(1);
        }
        *formats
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
