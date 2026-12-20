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
    #[cfg(any(target_os = "linux", windows, target_os = "android"))]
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

/// A picture left on the GPU: the exported surface, and whatever keeps it from being
/// reused while sampled (a cloned FFmpeg frame on Linux, a decode-pool slot reference for
/// Vulkan-decoded pictures).
#[cfg(any(target_os = "linux", windows, target_os = "android"))]
#[derive(Clone)]
pub struct GpuPicture {
    pub surface: std::sync::Arc<divax_engine::video_frames::Surface>,
    /// Raw bits of the decode `VkImage` on the renderer's device (0 for DMA-BUF surfaces).
    pub vk_image: u64,
    pub keep: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
}

/// A platform H.264 decoder: the thin interface every `HostDecoder` implements over its OS
/// native decode API (libavcodec/VA-API on Linux, VideoToolbox on macOS/iOS, Media
/// Foundation on Windows, MediaCodec on Android). Decoded pictures reach the renderer as
/// shared NV12 textures with no extra copy layer (`DecodedFrame::gpu` on Linux).
///
/// A Vulkan video-decode backend (`VK_KHR_video_decode_h264`, decode in the renderer's own
/// `VkDevice`, pictures as `VkImage`s) joins behind this trait where the device exposes
/// it — see `divax_vulkan::video_decode_supported`; the native APIs above remain the paths
/// where it does not (e.g. older Intel integrated GPUs on Linux).
pub trait VideoDecoder {
    /// Whether `decode` returns pictures in display order (caller still sorts if false).
    const DISPLAY_ORDER: bool;
    fn new_decoder() -> Self
    where
        Self: Sized;
    /// Let the host decoder keep pictures on the GPU (zero-copy) when the renderer can
    /// sample them directly. Default: no-op (CPU pictures only).
    fn want_gpu_frames(&mut self, _on: bool) {}
    /// Decode one access unit; at most one picture out per call.
    fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<DecodedFrame>;
}

/// Vulkan video decode (`VK_KHR_video_decode_*`) on the shared device (Linux, Windows,
/// Android); see the module docs.
#[cfg(any(target_os = "linux", windows, target_os = "android"))]
pub mod vk;
