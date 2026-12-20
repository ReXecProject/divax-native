//! Windows H.264 decoding: Vulkan video (`VK_KHR_video_decode_h264`) in the renderer's
//! own `VkDevice` — the same zero-copy path as Linux (pictures as NV12 `VkImage`s sampled
//! where they were decoded). Media Foundation is no longer used; where the device offers
//! no Vulkan decode, movies stay black rather than falling back to a second decoder.

/// Windows decoder over the shared Vulkan device.
pub struct HostDecoder {
    vk: Option<divax_video::vk::VkDecoder>,
}

impl HostDecoder {
    /// Pictures come out in decode order; the caller sorts by PTS.
    pub const DISPLAY_ORDER: bool = false;

    pub fn new() -> Self {
        Self {
            vk: divax_video::vk::VkDecoder::new_if_supported(),
        }
    }

    pub fn want_gpu_frames(&mut self, _on: bool) {}

    pub fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<divax_video::DecodedFrame> {
        self.vk.as_mut().and_then(|vk| vk.decode(es, pts))
    }

    /// Flush at stream end: Vulkan decode is synchronous per access unit, nothing queued.
    pub fn finish(&mut self) -> Option<divax_video::DecodedFrame> {
        None
    }
}
