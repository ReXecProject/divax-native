//! macOS: VideoToolbox, one access unit in and (at most) one picture out per call, in decode
//! order; `avc_order` puts them in display order.

use divax_video::{DecodedFrame, parse_annex_b};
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
    static kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: *const c_void;
    static kCFBooleanTrue: *const c_void;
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

pub struct VtDecoder {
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
    /// Pictures come out in decode order: [`crate::avc_order`] sorts them.
    pub const DISPLAY_ORDER: bool = false;

    pub fn new() -> Self {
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
        // Hardware decoding, explicitly: on Apple Silicon every H.264 session runs on the
        // media engine; without the specification VideoToolbox may pick a software path.
        let spec = unsafe {
            let keys = [kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder];
            let vals = [kCFBooleanTrue];
            CFDictionaryCreate(
                null(),
                keys.as_ptr(),
                vals.as_ptr(),
                1,
                (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
                (&raw const kCFTypeDictionaryValueCallBacks).cast(),
            )
        };
        let cb = VTDecompressionOutputCallbackRecord {
            decompression_output_callback: Some(output_cb),
            decompression_output_ref_con: self.sink.cast(),
        };
        let mut session: *const c_void = null();
        let st = unsafe {
            VTDecompressionSessionCreate(null(), desc, spec, attrs, &cb, &mut session)
        };
        if !spec.is_null() {
            unsafe { CFRelease(spec) };
        }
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

    pub fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<DecodedFrame> {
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

    pub fn finish(&mut self) -> Option<DecodedFrame> {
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

pub use VtDecoder as HostDecoder;
