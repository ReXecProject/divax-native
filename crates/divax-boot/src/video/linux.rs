//! Linux: FFmpeg's H.264 decoder (libavcodec), loaded when the first movie starts (`dlopen`).
//!
//! DivaX's AppImage carries a libavcodec built with only the H.264 decoder (LGPL), in its
//! `lib` folder; `DIVAX_FFMPEG_DIR` names another folder, and the system's FFmpeg is the last
//! resort. Without any, movies show black, as before.
//!
//! The decoder runs in low-delay mode: each access unit gives its picture back at once, in
//! decode order, as VideoToolbox does on macOS, and `avc_order` puts them in display order.
//! Only the stable head of FFmpeg's structures is touched (`AVPacket.data`, `AVFrame.data`,
//! `linesize`, `width`, `height`, `format`), laid out the same from FFmpeg 4 to 8
//! (offsets measured in FFmpeg 8's headers too; hardware decode covers libavcodec 61..=63).

use super::DecodedFrame;
use divax_engine::video_frames::{Plane, Surface};
use std::collections::{HashMap, VecDeque};
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::Arc;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::path::PathBuf;

const AV_CODEC_ID_H264: c_int = 27;
const AV_PIX_FMT_YUV420P: c_int = 0;
const AV_PIX_FMT_YUVJ420P: c_int = 12;
const AV_PIX_FMT_NV12: c_int = 23;
/// `AV_HWDEVICE_TYPE_QSV`.
const AV_HWDEVICE_TYPE_QSV: c_int = 5;
/// `AV_HWDEVICE_TYPE_VAAPI` (FFmpeg builds that keep the decoder).
const AV_HWDEVICE_TYPE_VAAPI: c_int = 3;
/// `AV_HWDEVICE_TYPE_CUDA`: NVIDIA's decoder (NVDEC), for the proprietary driver.
const AV_HWDEVICE_TYPE_CUDA: c_int = 2;
/// `AVCodecContext` fields (FFmpeg 7 / libavcodec 61; measured identical in FFmpeg 8's
/// libavcodec 62/63 headers, so the hardware table covers 61..=63).
const HW_DEVICE_CTX: usize = 560;
const GET_FORMAT: usize = 192;
/// libavcodec majors whose `AVCodecContext` layout this table was measured against:
/// 61 (FFmpeg 7) and 62/63 (FFmpeg 8), including `AVPacket`/`AVFrame` (the same offsets).
/// A newer major stays software-only until its offsets are measured too.
fn hw_major_ok(major: c_uint) -> bool {
    (61..=63).contains(&major)
}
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
    frame_clone: unsafe extern "C" fn(*const c_void) -> *mut c_void,
    frame_free: unsafe extern "C" fn(*mut *mut c_void),
}

/// libva's calls for handing a decoded surface out as DMA-BUFs.
struct Va {
    sync: unsafe extern "C" fn(*mut c_void, c_uint) -> c_int,
    export: unsafe extern "C" fn(*mut c_void, c_uint, c_uint, c_uint, *mut c_void) -> c_int,
}

fn va() -> Option<&'static Va> {
    static VA: std::sync::OnceLock<Option<Va>> = std::sync::OnceLock::new();
    VA.get_or_init(|| {
        // SAFETY: the libva FFmpeg already loaded; its pointers are cast to libva's signatures.
        unsafe {
            let lib = libc::dlopen(c"libva.so.2".as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD);
            if lib.is_null() {
                return None;
            }
            let sym = |name: &CStr| {
                let p = libc::dlsym(lib, name.as_ptr());
                (!p.is_null()).then_some(p)
            };
            Some(Va {
                sync: symbol(sym(c"vaSyncSurface")?),
                export: symbol(sym(c"vaExportSurfaceHandle")?),
            })
        }
    })
    .as_ref()
}

/// `VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2`; `VA_EXPORT_SURFACE_READ_ONLY` and
/// `VA_EXPORT_SURFACE_SEPARATE_LAYERS`.
const VA_DRM_PRIME_2: c_uint = 0x4000_0000;
const VA_EXPORT_READ_SEPARATE: c_uint = 0x1 | 0x4;
/// DRM fourccs of NV12's two layers when exported apart: `R8  ` and `GR88`.
const DRM_R8: u32 = u32::from_le_bytes(*b"R8  ");
const DRM_GR88: u32 = u32::from_le_bytes(*b"GR88");

/// A reference to a decoded hardware frame: its surface is not reused while this lives.
pub(crate) struct KeptFrame {
    frame: *mut c_void,
    free: unsafe extern "C" fn(*mut *mut c_void),
}

// SAFETY: FFmpeg frames may be freed from any thread; this one is only freed.
unsafe impl Send for KeptFrame {}
// SAFETY: as above; nothing reads it.
unsafe impl Sync for KeptFrame {}

impl Drop for KeptFrame {
    fn drop(&mut self) {
        // SAFETY: a frame from `av_frame_clone`, freed once.
        unsafe { (self.free)(&mut self.frame) };
    }
}

/// A picture left on the GPU: the exported surface, and the frame that keeps it.
#[derive(Clone)]
pub(crate) struct GpuPicture {
    pub surface: Arc<Surface>,
    pub keep: Arc<KeptFrame>,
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
    // A pair dropped into the data folder is found with no environment set (source
    // builds have no AppImage `lib` beside them): hardware pair first, by design.
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    if let Some(d) = data {
        let d = d.join("divax");
        dirs.push(d.join("ffmpeg-hw"));
        dirs.push(d.join("ffmpeg"));
    }
    dirs
}

/// The system's library folders. The system FFmpeg is opened by full path from these: by name,
/// `dlopen` searches the program's `RUNPATH` (`$ORIGIN/lib`) first and finds DivaX's own
/// software-only libavcodec of the same name, so the system's GPU decoder was never tried.
fn system_dirs() -> Vec<PathBuf> {
    let arch = std::env::consts::ARCH;
    [
        format!("/usr/lib/{arch}-linux-gnu"),
        format!("/lib/{arch}-linux-gnu"),
        "/usr/lib64".into(),
        "/usr/lib".into(),
        "/lib64".into(),
        "/usr/local/lib".into(),
    ]
    .into_iter()
    .map(PathBuf::from)
    .filter(|d| d.is_dir())
    .collect()
}

const UTIL_NAMES: &[&str] = &[
    "libavutil.so.61",
    "libavutil.so.60",
    "libavutil.so.59",
    "libavutil.so.58",
    "libavutil.so.57",
    "libavutil.so.56",
];
const CODEC_NAMES: &[&str] = &[
    "libavcodec.so.63",
    "libavcodec.so.62",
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

/// The first folder of `folders` holding both libraries, opened by full path.
fn load_pair_from(folders: &[PathBuf]) -> Option<(*mut c_void, *mut c_void)> {
    folders.iter().find_map(|dir| {
        let open = |names: &[&str]| {
            names.iter().find_map(|n| {
                let c = CString::new(dir.join(n).display().to_string()).ok()?;
                // SAFETY: a NUL-terminated path; the library is never closed.
                let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
                (!h.is_null()).then_some(h)
            })
        };
        Some((open(UTIL_NAMES)?, open(CODEC_NAMES)?))
    })
}

/// Whether the FFmpeg in `folder` (the system's when `None`) decodes H.264 on the GPU, without
/// leaving it loaded: DivaX's bundled libavcodec is software-only, so a hardware build in
/// `DIVAX_FFMPEG_DIR` (or the program's `lib`) is preferred over it.
fn has_hw_decoder(folder: Option<&PathBuf>) -> bool {
    let system = system_dirs();
    let dirs = match folder {
        Some(dir) => std::slice::from_ref(dir),
        None => system.as_slice(),
    };
    // Util and codec from the same folder, so they are a matching pair.
    let pair = dirs.iter().find_map(|dir| {
        let at = |names: &[&str]| {
            names
                .iter()
                .find_map(|n| open_library(&dir.join(n).display().to_string()))
        };
        let util = at(UTIL_NAMES)?;
        match at(CODEC_NAMES) {
            Some(codec) => Some((util, codec)),
            None => {
                // SAFETY: a handle from `dlopen`, closed once.
                unsafe { libc::dlclose(util) };
                None
            }
        }
    });
    let Some((util, codec)) = pair else {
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
            hw_major_ok(version() >> 16) && !hw_backends_of(find, configs).is_empty()
        }
    };
    // SAFETY: handles from `dlopen`, closed once.
    unsafe {
        libc::dlclose(codec);
        libc::dlclose(util);
    }
    ok
}

/// The H.264 decoder's hardware backends in the order they are tried: VA-API (Intel and AMD
/// through Mesa, NVIDIA through nvidia-vaapi-driver), NVDEC (NVIDIA's own driver), then Quick
/// Sync. Each with the pixel format it produces.
fn hw_backends_of(
    find_decoder: unsafe extern "C" fn(c_int) -> *const c_void,
    get_hw_config: unsafe extern "C" fn(*const c_void, c_int) -> *const HwConfig,
) -> Vec<(c_int, c_int)> {
    // SAFETY: FFmpeg's decoder and its hardware configurations.
    unsafe {
        let codec = find_decoder(AV_CODEC_ID_H264);
        if codec.is_null() {
            return Vec::new();
        }
        let mut found = Vec::new();
        let mut at = 0;
        while let Some(config) = get_hw_config(codec, at).as_ref() {
            found.push((config.device_type, config.pix_fmt));
            at += 1;
        }
        [AV_HWDEVICE_TYPE_VAAPI, AV_HWDEVICE_TYPE_CUDA, AV_HWDEVICE_TYPE_QSV]
            .into_iter()
            .filter_map(|kind| found.iter().copied().find(|(k, _)| *k == kind))
            .collect()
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
            Some(None) => load_pair_from(&system_dirs()).or_else(|| load_pair(&dirs))?,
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
            let hw = if want_hw && hw_major_ok(version() >> 16) {
                Some(Hw {
                    find_decoder: symbol(sym(codec, c"avcodec_find_decoder")?),
                    get_hw_config: symbol(sym(codec, c"avcodec_get_hw_config")?),
                    device_create: symbol(sym(util, c"av_hwdevice_ctx_create")?),
                    transfer: symbol(sym(util, c"av_hwframe_transfer_data")?),
                    frame_clone: symbol(sym(util, c"av_frame_clone")?),
                    frame_free: symbol(sym(util, c"av_frame_free")?),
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
    /// The VA-API display, when decoding through VA-API: its surfaces can be exported.
    va_display: *mut c_void,
    /// The game reads the next pictures as NV12 from a buffer of their size, and a renderer
    /// samples DMA-BUFs: leave them on the GPU.
    gpu_out: bool,
    /// Surfaces exported so far, by VA surface id (until the decoder is reopened).
    exported: HashMap<c_uint, Arc<Surface>>,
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
            va_display: std::ptr::null_mut(),
            gpu_out: false,
            exported: HashMap::new(),
            decoded_any: false,
            queue: VecDeque::new(),
            logged: false,
            failed: false,
        }
    }

    /// Leave the next pictures on the GPU when the decoder and a renderer can (`on`), else
    /// copy them out.
    pub(crate) fn want_gpu_frames(&mut self, on: bool) {
        self.gpu_out = on && divax_engine::video_frames::accepted();
    }

    /// The picture in `self.frame` (a VA-API surface) as DMA-BUFs: waits for its decode, and
    /// exports the surface the first time it is seen. `None` turns GPU pictures off.
    fn gpu_picture(&mut self, hw: &Hw) -> Option<GpuPicture> {
        let picture = self.gpu_picture_or_why(hw);
        if let Err(why) = &picture {
            eprintln!("[video] pictures are copied out of the GPU: {why}");
            self.gpu_out = false;
            divax_engine::video_frames::refuse();
        }
        picture.ok()
    }

    fn gpu_picture_or_why(&mut self, hw: &Hw) -> Result<GpuPicture, String> {
        let va = va().ok_or("no libva")?;
        if self.va_display.is_null() {
            return Err("not decoding through VA-API".into());
        }
        // SAFETY: a received hardware frame: `data[3]` holds its VASurfaceID.
        let id = unsafe { *self.frame.cast::<u8>().add(24).cast::<usize>() } as c_uint;
        // SAFETY: the display FFmpeg decodes with, and one of its surfaces.
        if unsafe { (va.sync)(self.va_display, id) } != 0 {
            return Err("the decode did not finish".into());
        }
        // A driver may move a surface to another buffer after it was exported (Intel's does
        // with the first surface, after its first decode): what was imported then shows a
        // stale picture. Exporting again costs one call, and says whether it is still there.
        let fresh = self.export(va, id)?;
        let surface = match self.exported.get(&id) {
            Some(s) if same_buffer(s, &fresh) => s.clone(),
            known => {
                let first = self.exported.is_empty() && known.is_none();
                let s = Arc::new(fresh);
                self.exported.insert(id, s.clone());
                if first {
                    eprintln!(
                        "[video] pictures stay on the GPU ({}x{}, modifier 0x{:x})",
                        s.width, s.height, s.modifier
                    );
                }
                s
            }
        };
        // SAFETY: a frame received from the decoder; the clone holds the surface.
        let clone = unsafe { (hw.frame_clone)(self.frame) };
        if clone.is_null() {
            return Err("cannot keep the picture".into());
        }
        Ok(GpuPicture {
            surface,
            keep: Arc::new(KeptFrame {
                frame: clone,
                free: hw.frame_free,
            }),
        })
    }

    /// Export surface `id` as two DMA-BUF layers (luma, chroma).
    fn export(&self, va: &Va, id: c_uint) -> Result<Surface, String> {
        // `VADRMPRIMESurfaceDescriptor`: 16 bytes of header, 4 objects of 16, the layer count
        // at 80, then 4 layers of 56 bytes from 84.
        // Words, for the descriptor's 8-byte alignment.
        let mut words = [0u64; 40];
        // SAFETY: the descriptor is the size libva writes, aligned as it is declared.
        let status = unsafe {
            (va.export)(
                self.va_display,
                id,
                VA_DRM_PRIME_2,
                VA_EXPORT_READ_SEPARATE,
                words.as_mut_ptr().cast(),
            )
        };
        let d: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        if status != 0 {
            return Err(format!("vaExportSurfaceHandle: {status}"));
        }
        let u32_at = |at: usize| u32::from_le_bytes(d[at..at + 4].try_into().unwrap());
        let u64_at = |at: usize| u64::from_le_bytes(d[at..at + 8].try_into().unwrap());
        let objects = (u32_at(12) as usize).min(4);
        // Own every descriptor the export opened, so each is closed.
        // SAFETY: libva hands these file descriptors to the caller.
        let fds: Vec<OwnedFd> = (0..objects)
            .map(|i| unsafe { OwnedFd::from_raw_fd(u32_at(16 + 16 * i) as i32) })
            .collect();
        let layers = u32_at(80) as usize;
        let layer = |l: usize| {
            let at = 84 + 56 * l;
            (u32_at(at), u32_at(at + 4), u32_at(at + 8) as usize, u32_at(at + 24), u32_at(at + 40))
        };
        if layers != 2 {
            return Err(format!("{layers} layers"));
        }
        let (luma, chroma) = (layer(0), layer(1));
        if (luma.0, chroma.0) != (DRM_R8, DRM_GR88) || luma.1 != 1 || chroma.1 != 1 {
            return Err(format!("layers 0x{:08x}/0x{:08x}", luma.0, chroma.0));
        }
        let modifier_of = |object: usize| (object < objects).then(|| u64_at(16 + 16 * object + 8));
        let modifier = modifier_of(luma.2).ok_or("bad object index")?;
        if modifier_of(chroma.2) != Some(modifier) {
            return Err("the planes are laid out differently".into());
        }
        let plane = |(_, _, object, offset, pitch): (u32, u32, usize, u32, u32)| {
            Ok::<_, String>(Plane {
                fd: fds[object].try_clone().map_err(|e| e.to_string())?,
                offset,
                pitch,
            })
        };
        Ok(Surface {
            id: divax_engine::video_frames::surface_id(),
            width: u32_at(4),
            height: u32_at(8),
            modifier,
            luma: plane(luma)?,
            chroma: plane(chroma)?,
        })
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
            if let (false, Some(hw)) = (self.force_software, &av.hw) {
                // The first backend whose device comes up: a machine has one GPU's driver.
                for (kind, pix) in hw_backends_of(hw.find_decoder, hw.get_hw_config) {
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
                        // `AVBufferRef::data` → `AVHWDeviceContext::hwctx` →
                        // `AVVAAPIDeviceContext::display` (FFmpeg 7's layout).
                        if kind == AV_HWDEVICE_TYPE_VAAPI {
                            let ctx = *device.cast::<u8>().add(8).cast::<*const u8>();
                            let hwctx = *ctx.add(16).cast::<*const *mut c_void>();
                            if !hwctx.is_null() {
                                self.va_display = *hwctx;
                            }
                        }
                        HW_PIX.store(pix, std::sync::atomic::Ordering::Relaxed);
                        self.backend = match kind {
                            AV_HWDEVICE_TYPE_VAAPI => "VA-API (GPU)",
                            AV_HWDEVICE_TYPE_CUDA => "NVDEC (GPU)",
                            _ => "Intel Quick Sync (GPU)",
                        };
                        break;
                    }
                    device = std::ptr::null_mut();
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
                // Pictures left on the GPU hold their surfaces a few frames longer.
                (av.opt_set)(self.context, c"extra_hw_frames".as_ptr(), c"12".as_ptr(), 0);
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
                HW_PIX.store(0, std::sync::atomic::Ordering::Relaxed);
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
        self.va_display = std::ptr::null_mut();
        self.exported.clear();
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
                let hw_pix = HW_PIX.load(std::sync::atomic::Ordering::Relaxed);
                if hw_pix != 0
                    && format == hw_pix
                    && self.gpu_out
                    && let Some(hw) = &av.hw
                    && let Some(picture) = self.gpu_picture(hw)
                {
                    self.decoded_any = true;
                    self.queue.push_back(DecodedFrame {
                        width: *f.add(FRAME_WIDTH).cast::<c_int>() as u32,
                        height: *f.add(FRAME_HEIGHT).cast::<c_int>() as u32,
                        y_plane: Vec::new(),
                        uv_plane: Vec::new(),
                        pts,
                        gpu: Some(picture),
                    });
                    (av.frame_unref)(self.frame);
                    continue;
                }
                if hw_pix != 0
                    && format == hw_pix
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
                        gpu: None,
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

/// Whether two exports of a surface describe the same memory, laid out the same way.
fn same_buffer(a: &Surface, b: &Surface) -> bool {
    use std::os::fd::AsRawFd;
    let identity = |p: &Plane| {
        // SAFETY: fstat on a descriptor the plane owns.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let ok = unsafe { libc::fstat(p.fd.as_raw_fd(), &mut st) } == 0;
        ok.then_some((st.st_dev, st.st_ino, p.offset, p.pitch))
    };
    let (la, ca) = (identity(&a.luma), identity(&a.chroma));
    la.is_some()
        && ca.is_some()
        && (la, ca) == (identity(&b.luma), identity(&b.chroma))
        && (a.width, a.height, a.modifier) == (b.width, b.height, b.modifier)
}
