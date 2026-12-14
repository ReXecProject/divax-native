//! The picture types every platform H.264 decoder produces: one decoded frame
//! (tight Y and interleaved-UV planes, in display order once the caller sorts
//! them) and the Annex-B splitter the decoders share. The decoders themselves
//! live in `crates/platform/<os>/divax-video-<os>` (VideoToolbox on macOS,
//! libavcodec on Linux, Media Foundation on Windows, MediaCodec on Android).

/// One decoded picture: full-size luma and half-size interleaved chroma, tight.
#[derive(Clone)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub y_plane: Vec<u8>,
    pub uv_plane: Vec<u8>,
    pub pts: (u32, u32),
    /// A picture left on the GPU (its planes above are empty).
    #[cfg(target_os = "linux")]
    pub gpu: Option<GpuPicture>,
}

/// Split an Annex-B byte stream (`00 00 01` or `00 00 00 01` start codes) into raw NAL units.
pub fn parse_annex_b(es: &[u8]) -> Vec<&[u8]> {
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

/// A reference to a decoded hardware frame: its surface is not reused while this lives
/// (Linux/FFmpeg only: the frame is cloned with `av_frame_clone`, freed once).
#[cfg(target_os = "linux")]
pub struct KeptFrame {
    pub frame: *mut std::ffi::c_void,
    pub free: unsafe extern "C" fn(*mut *mut std::ffi::c_void),
}

// SAFETY: FFmpeg frames may be freed from any thread; this one is only freed.
#[cfg(target_os = "linux")]
unsafe impl Send for KeptFrame {}
// SAFETY: as above; nothing reads it.
#[cfg(target_os = "linux")]
unsafe impl Sync for KeptFrame {}

#[cfg(target_os = "linux")]
impl Drop for KeptFrame {
    fn drop(&mut self) {
        // SAFETY: a frame from `av_frame_clone`, freed once.
        unsafe { (self.free)(&mut self.frame) };
    }
}

/// A picture left on the GPU: the exported surface, and the frame that keeps it.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct GpuPicture {
    pub surface: std::sync::Arc<divax_engine::video_frames::Surface>,
    pub keep: std::sync::Arc<KeptFrame>,
}
