//! SceVideodec / SceAvcdec on the host, following Vita3K's `modules/SceVideodec`: decoders are
//! created and sized exactly as there, and every access unit given to `sceAvcdecDecode` is decoded
//! via VideoToolbox on macOS (falling back to black frames elsewhere) at the stream's size.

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
const PIC_FRAME_HEIGHT: u32 = 16;
const PIC_HORIZONTAL: u32 = 20;
const PIC_VERTICAL: u32 = 24;
const PIC_ALPHA: u32 = 44;
const PIC_PLANES: u32 = 60;
const PIC_PTS: u32 = 92;

/// `SceAvcdecAu` offsets: `pts` (8 B), `dts` (8 B), `es.pBuf` (4 B at 16), `es.size` (4 B at 20).
const AU_ES_BUF: u32 = 16;
const AU_ES_SIZE: u32 = 20;

#[derive(Clone)]
pub(crate) struct DecodedFrame {
    width: u32,
    height: u32,
    y_plane: Vec<u8>,
    uv_plane: Vec<u8>,
    pts: (u32, u32),
}

struct Decoder {
    width: u32,
    height: u32,
    /// The last picture's timestamp, and whether a decode happened since the last stop.
    pts: (u32, u32),
    running: bool,
    last_frame: Option<DecodedFrame>,
    /// Pictures held back to come out in display order.
    order: crate::avc_order::DisplayOrder<DecodedFrame>,
    #[cfg(target_os = "macos")]
    vt: vt::VtDecoder,
}

/// When (ns since boot) the game last decoded a picture; `0` = never.
static LAST_DECODE_NS: AtomicU64 = AtomicU64::new(0);

/// Whether a movie is playing now.
pub fn playing() -> bool {
    movie_playing(crate::devices::boot_time().elapsed().as_nanos() as u64)
}

/// Whether a movie is playing: a picture was decoded in the last quarter second.
pub(crate) fn movie_playing(now_ns: u64) -> bool {
    let last = LAST_DECODE_NS.load(Ordering::Relaxed);
    last != 0 && now_ns.saturating_sub(last) < 250_000_000
}

fn decoders() -> std::sync::MutexGuard<'static, HashMap<u32, Decoder>> {
    static D: OnceLock<Mutex<HashMap<u32, Decoder>>> = OnceLock::new();
    D.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Split an Annex-B byte stream (`00 00 01` or `00 00 00 01` start codes) into raw NAL units.
pub(crate) fn parse_annex_b(es: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0;
    let mut nal_start: Option<usize> = None;
    while i < es.len() {
        let sc_len = if es[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if es[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            0
        };
        if sc_len > 0 {
            if let Some(start) = nal_start
                && start < i
            {
                nals.push(&es[start..i]);
            }
            i += sc_len;
            nal_start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(start) = nal_start
        && start < es.len()
    {
        nals.push(&es[start..]);
    }
    nals
}

#[cfg(target_os = "macos")]
mod vt {
    use super::{DecodedFrame, parse_annex_b};
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    #[link(name = "VideoToolbox", kind = "framework")]
    unsafe extern "C" {}
    #[link(name = "CoreMedia", kind = "framework")]
    unsafe extern "C" {}
    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {}
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {}

    const K_CF_NUMBER_SINT32_TYPE: isize = 3;
    const K_CV_PIXEL_FORMAT_420_BIPLANAR_VIDEO_RANGE: i32 = 0x3432_3076; // '420v' (NV12)
    const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
    const K_CMBLOCK_BUFFER_ASSURE_MEMORY_NOW_FLAG: u32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CMTime {
        value: i64,
        timescale: i32,
        flags: u32,
        epoch: i64,
    }

    const K_CMTIME_FLAGS_VALID: u32 = 1;
    const K_CMTIME_INVALID: CMTime = CMTime {
        value: 0,
        timescale: 0,
        flags: 0,
        epoch: 0,
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CMSampleTimingInfo {
        duration: CMTime,
        presentation_time_stamp: CMTime,
        decode_time_stamp: CMTime,
    }

    type VTDecompressionOutputCallback = extern "C" fn(
        decompression_output_ref_con: *mut c_void,
        source_frame_ref_con: *mut c_void,
        status: i32,
        info_flags: u32,
        image_buffer: *const c_void,
        presentation_time_stamp: CMTime,
        presentation_duration: CMTime,
    );

    #[repr(C)]
    struct VTDecompressionOutputCallbackRecord {
        decompression_output_callback: Option<VTDecompressionOutputCallback>,
        decompression_output_ref_con: *mut c_void,
    }

    unsafe extern "C" {
        static kCVPixelBufferPixelFormatTypeKey: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: u8;
        static kCFTypeDictionaryValueCallBacks: u8;

        fn CFRelease(cf: *const c_void);
        fn CFNumberCreate(
            allocator: *const c_void,
            the_type: isize,
            value_ptr: *const c_void,
        ) -> *const c_void;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;

        fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
            allocator: *const c_void,
            parameter_set_count: usize,
            parameter_set_pointers: *const *const u8,
            parameter_set_sizes: *const usize,
            nal_unit_header_length: i32,
            format_description_out: *mut *const c_void,
        ) -> i32;
        fn CMBlockBufferCreateWithMemoryBlock(
            structure_allocator: *const c_void,
            memory_block: *mut c_void,
            block_length: usize,
            block_allocator: *const c_void,
            custom_block_source: *const c_void,
            offset_to_data: usize,
            data_length: usize,
            flags: u32,
            block_buffer_out: *mut *const c_void,
        ) -> i32;
        fn CMBlockBufferReplaceDataBytes(
            source_bytes: *const c_void,
            destination_buffer: *const c_void,
            offset_into_destination: usize,
            data_length: usize,
        ) -> i32;
        fn CMSampleBufferCreateReady(
            allocator: *const c_void,
            data_buffer: *const c_void,
            format_description: *const c_void,
            num_samples: isize,
            num_sample_timing_entries: isize,
            sample_timing_array: *const CMSampleTimingInfo,
            num_sample_size_entries: isize,
            sample_size_array: *const usize,
            sample_buffer_out: *mut *const c_void,
        ) -> i32;

        fn VTDecompressionSessionCreate(
            allocator: *const c_void,
            video_format_description: *const c_void,
            video_decoder_specification: *const c_void,
            destination_image_buffer_attributes: *const c_void,
            output_callback: *const VTDecompressionOutputCallbackRecord,
            decompression_session_out: *mut *const c_void,
        ) -> i32;
        fn VTDecompressionSessionDecodeFrame(
            session: *const c_void,
            sample_buffer: *const c_void,
            decode_flags: u32,
            source_frame_ref_con: *mut c_void,
            info_flags_out: *mut u32,
        ) -> i32;
        fn VTDecompressionSessionFinishDelayedFrames(session: *const c_void) -> i32;
        fn VTDecompressionSessionInvalidate(session: *const c_void);

        fn CVPixelBufferLockBaseAddress(pixel_buffer: *const c_void, lock_flags: u64) -> i32;
        fn CVPixelBufferUnlockBaseAddress(pixel_buffer: *const c_void, unlock_flags: u64) -> i32;
        fn CVPixelBufferGetWidth(pixel_buffer: *const c_void) -> usize;
        fn CVPixelBufferGetHeight(pixel_buffer: *const c_void) -> usize;
        fn CVPixelBufferGetBaseAddressOfPlane(
            pixel_buffer: *const c_void,
            plane_index: usize,
        ) -> *const u8;
        fn CVPixelBufferGetBytesPerRowOfPlane(
            pixel_buffer: *const c_void,
            plane_index: usize,
        ) -> usize;
    }

    #[derive(Default)]
    struct OutputSink {
        queue: VecDeque<DecodedFrame>,
        logged_err: bool,
    }

    extern "C" fn output_cb(
        ref_con: *mut c_void,
        _src_ref: *mut c_void,
        status: i32,
        _info_flags: u32,
        image_buffer: *const c_void,
        pts: CMTime,
        _dur: CMTime,
    ) {
        if ref_con.is_null() {
            return;
        }
        // SAFETY: `ref_con` points to the heap-boxed `OutputSink` owned by `VtDecoder`.
        let sink = unsafe { &mut *ref_con.cast::<OutputSink>() };
        if status != 0 || image_buffer.is_null() {
            if status != 0 && !sink.logged_err {
                sink.logged_err = true;
                eprintln!("[video] VideoToolbox frame error: {status}");
            }
            return;
        }
        // SAFETY: `image_buffer` is a valid CVPixelBuffer retained across this callback.
        unsafe {
            if CVPixelBufferLockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) != 0 {
                return;
            }
            let w = CVPixelBufferGetWidth(image_buffer);
            let h = CVPixelBufferGetHeight(image_buffer);
            let base0 = CVPixelBufferGetBaseAddressOfPlane(image_buffer, 0);
            let stride0 = CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 0);
            let base1 = CVPixelBufferGetBaseAddressOfPlane(image_buffer, 1);
            let stride1 = CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 1);
            if w > 0
                && h > 0
                && !base0.is_null()
                && stride0 >= w
                && !base1.is_null()
                && stride1 >= w
            {
                let mut y_plane = Vec::with_capacity(w * h);
                for y in 0..h {
                    y_plane
                        .extend_from_slice(std::slice::from_raw_parts(base0.add(y * stride0), w));
                }
                let ch = h / 2;
                let mut uv_plane = Vec::with_capacity(w * ch);
                for y in 0..ch {
                    uv_plane
                        .extend_from_slice(std::slice::from_raw_parts(base1.add(y * stride1), w));
                }
                let raw_pts = pts.value as u64;
                sink.queue.push_back(DecodedFrame {
                    width: w as u32,
                    height: h as u32,
                    y_plane,
                    uv_plane,
                    pts: ((raw_pts >> 32) as u32, raw_pts as u32),
                });
            }
            CVPixelBufferUnlockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
        }
    }

    pub(crate) struct VtDecoder {
        sps: Option<Vec<u8>>,
        pps: Option<Vec<u8>>,
        format_desc: *const c_void,
        session: *const c_void,
        sink: *mut OutputSink,
        logged_err: bool,
        /// Decode-order counter, the timestamp of access units the game gives none (pts = -1).
        counter: i64,
    }

    // SAFETY: Protected behind the `decoders()` mutex and only called while locked.
    unsafe impl Send for VtDecoder {}

    impl VtDecoder {
        pub(crate) fn new() -> Self {
            Self {
                sps: None,
                pps: None,
                format_desc: null(),
                session: null(),
                sink: Box::into_raw(Box::new(OutputSink::default())),
                logged_err: false,
                counter: 0,
            }
        }

        fn destroy_session(&mut self) {
            unsafe {
                if !self.session.is_null() {
                    VTDecompressionSessionInvalidate(self.session);
                    CFRelease(self.session);
                    self.session = null();
                }
                if !self.format_desc.is_null() {
                    CFRelease(self.format_desc);
                    self.format_desc = null();
                }
            }
        }

        fn ensure_session(&mut self) -> bool {
            if self.sps.is_none() || self.pps.is_none() {
                return false;
            }
            self.destroy_session();
            let (Some(sps), Some(pps)) = (&self.sps, &self.pps) else {
                return false;
            };
            let ptrs = [sps.as_ptr(), pps.as_ptr()];
            let sizes = [sps.len(), pps.len()];
            let mut desc: *const c_void = null();
            let status = unsafe {
                CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    null(),
                    2,
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    &mut desc,
                )
            };
            if status != 0 || desc.is_null() {
                if !self.logged_err {
                    self.logged_err = true;
                    eprintln!("[video] H.264 parameter set error: {status}");
                }
                return false;
            }
            let fmt_val = K_CV_PIXEL_FORMAT_420_BIPLANAR_VIDEO_RANGE;
            let num = unsafe {
                CFNumberCreate(null(), K_CF_NUMBER_SINT32_TYPE, (&raw const fmt_val).cast())
            };
            let attrs = if !num.is_null() {
                unsafe {
                    let keys = [kCVPixelBufferPixelFormatTypeKey];
                    let vals = [num];
                    let d = CFDictionaryCreate(
                        null(),
                        keys.as_ptr(),
                        vals.as_ptr(),
                        1,
                        (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
                        (&raw const kCFTypeDictionaryValueCallBacks).cast(),
                    );
                    CFRelease(num);
                    d
                }
            } else {
                null()
            };
            let cb = VTDecompressionOutputCallbackRecord {
                decompression_output_callback: Some(output_cb),
                decompression_output_ref_con: self.sink.cast(),
            };
            let mut session: *const c_void = null();
            let st = unsafe {
                VTDecompressionSessionCreate(null(), desc, null(), attrs, &cb, &mut session)
            };
            if !attrs.is_null() {
                unsafe { CFRelease(attrs) };
            }
            if st != 0 || session.is_null() {
                unsafe { CFRelease(desc) };
                if !self.logged_err {
                    self.logged_err = true;
                    eprintln!("[video] cannot open a VideoToolbox session: {st}");
                }
                return false;
            }
            self.format_desc = desc;
            self.session = session;
            true
        }

        pub(crate) fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<DecodedFrame> {
            let mut avcc = Vec::new();
            let mut params_changed = false;
            for nal in parse_annex_b(es) {
                let Some(&first) = nal.first() else {
                    continue;
                };
                match first & 0x1F {
                    7 => {
                        if self.sps.as_deref() != Some(nal) {
                            self.sps = Some(nal.to_vec());
                            params_changed = true;
                        }
                    }
                    8 => {
                        if self.pps.as_deref() != Some(nal) {
                            self.pps = Some(nal.to_vec());
                            params_changed = true;
                        }
                    }
                    9 => {} // Access unit delimiter: not included in AVCC payloads.
                    _ => {
                        avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                        avcc.extend_from_slice(nal);
                    }
                }
            }
            if (params_changed || self.session.is_null()) && !self.ensure_session() {
                return None;
            }
            if avcc.is_empty() || self.session.is_null() {
                return self.pop_frame();
            }

            let mut bb: *const c_void = null();
            let st = unsafe {
                CMBlockBufferCreateWithMemoryBlock(
                    null(),
                    null_mut(),
                    avcc.len(),
                    null(),
                    null(),
                    0,
                    avcc.len(),
                    K_CMBLOCK_BUFFER_ASSURE_MEMORY_NOW_FLAG,
                    &mut bb,
                )
            };
            if st != 0 || bb.is_null() {
                if !self.logged_err {
                    self.logged_err = true;
                    eprintln!("[video] CMBlockBufferCreateWithMemoryBlock error: {st}");
                }
                return self.pop_frame();
            }
            let st =
                unsafe { CMBlockBufferReplaceDataBytes(avcc.as_ptr().cast(), bb, 0, avcc.len()) };
            if st != 0 {
                if !self.logged_err {
                    self.logged_err = true;
                    eprintln!("[video] CMBlockBufferReplaceDataBytes error: {st}");
                }
                unsafe { CFRelease(bb) };
                return self.pop_frame();
            }

            // The game passes no timestamps; the decoder still needs distinct ones to put B-frames
            // back in display order.
            let pts_val = if pts == (u32::MAX, u32::MAX) {
                self.counter
            } else {
                (i64::from(pts.0) << 32) | i64::from(pts.1)
            };
            self.counter += 1;
            let timing = CMSampleTimingInfo {
                duration: K_CMTIME_INVALID,
                presentation_time_stamp: CMTime {
                    value: pts_val,
                    timescale: 90_000,
                    flags: K_CMTIME_FLAGS_VALID,
                    epoch: 0,
                },
                decode_time_stamp: K_CMTIME_INVALID,
            };
            let sample_size = avcc.len();
            let mut sb: *const c_void = null();
            let st = unsafe {
                CMSampleBufferCreateReady(
                    null(),
                    bb,
                    self.format_desc,
                    1,
                    1,
                    &timing,
                    1,
                    &sample_size,
                    &mut sb,
                )
            };
            unsafe { CFRelease(bb) };
            if st != 0 || sb.is_null() {
                if !self.logged_err {
                    self.logged_err = true;
                    eprintln!("[video] CMSampleBufferCreateReady error: {st}");
                }
                return self.pop_frame();
            }
            let mut info_flags = 0u32;
            let st = unsafe {
                // Synchronous, one picture per call, in decode order; `avc_order` sorts them.
                VTDecompressionSessionDecodeFrame(self.session, sb, 0, null_mut(), &mut info_flags)
            };
            unsafe { CFRelease(sb) };
            if st != 0 && !self.logged_err {
                self.logged_err = true;
                eprintln!(
                    "[video] VTDecompressionSessionDecodeFrame error: {st} (es={} B)",
                    es.len()
                );
            }
            self.pop_frame()
        }

        pub(crate) fn finish(&mut self) -> Option<DecodedFrame> {
            if !self.session.is_null() {
                unsafe { VTDecompressionSessionFinishDelayedFrames(self.session) };
            }
            self.pop_frame()
        }

        fn pop_frame(&mut self) -> Option<DecodedFrame> {
            // SAFETY: `self.sink` stays valid until `Drop`.
            unsafe { (*self.sink).queue.pop_front() }
        }
    }

    impl Drop for VtDecoder {
        fn drop(&mut self) {
            self.destroy_session();
            if !self.sink.is_null() {
                // SAFETY: `self.sink` was created via `Box::into_raw`.
                drop(unsafe { Box::from_raw(self.sink) });
                self.sink = null_mut();
            }
        }
    }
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
            #[cfg(target_os = "macos")]
            vt: vt::VtDecoder::new(),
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
    let list = rd(mem, array + 8);
    let picture = rd(mem, list);
    if picture == 0 {
        return;
    }
    let pixel = rd(mem, picture + PIC_PIXEL_TYPE);
    let pitch = rd(mem, picture + PIC_PITCH).max(width);
    let rows = rd(mem, picture + PIC_FRAME_HEIGHT).max(height);
    let plane = rd(mem, picture + PIC_PLANES);
    let out_w = frame.map_or(width, |f| f.width);
    let out_h = frame.map_or(height, |f| f.height);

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
    }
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
        let key = d.order.key(&parse_annex_b(&es));
        #[cfg(target_os = "macos")]
        let decoded = d.vt.decode(&es, pts);
        #[cfg(not(target_os = "macos"))]
        let decoded: Option<DecodedFrame> = None;
        // Decode order in, display order out.
        let decoded = match (decoded, key) {
            (Some(f), Some(k)) => d.order.push(k, f),
            (f, _) => f,
        };
        if let Some(ref f) = decoded {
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
        d.running = true;
        (d.width, d.height, decoded, d.last_frame.clone())
    };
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
        #[cfg(target_os = "macos")]
        let finished = d.order.pop().or_else(|| d.vt.finish());
        #[cfg(not(target_os = "macos"))]
        let finished: Option<DecodedFrame> = d.order.pop();
        let out = (
            d.running,
            d.width,
            d.height,
            d.pts,
            finished.or_else(|| d.last_frame.clone()),
        );
        d.running = false;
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
    if decoders().remove(&handle).is_some() {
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
}
