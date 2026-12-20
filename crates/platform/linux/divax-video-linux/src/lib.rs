//! Linux H.264 decoding: libavcodec loaded with `dlopen` when the first movie
//! starts, hardware frames (VA-API / NVDEC export) where the driver offers
//! them. On other hosts this crate is a stub that decodes nothing, so the
//! workspace still builds there.

#[cfg(target_os = "linux")]
mod decoder;
#[cfg(target_os = "linux")]
pub use decoder::HostDecoder;

#[cfg(not(target_os = "linux"))]
pub use stub::HostDecoder;

#[cfg(not(target_os = "linux"))]
mod stub {
    use divax_video::DecodedFrame;

    /// No decoder off Linux: pictures stay black.
    pub struct HostDecoder;

    impl HostDecoder {
        pub const DISPLAY_ORDER: bool = true;

        pub fn new() -> Self {
            Self
        }

        pub fn want_gpu_frames(&mut self, _on: bool) {}

        pub fn decode(&mut self, _es: &[u8], _pts: (u32, u32)) -> Option<DecodedFrame> {
            None
        }

        pub fn finish(&mut self) -> Option<DecodedFrame> {
            None
        }
    }
}

impl divax_video::VideoDecoder for HostDecoder {
    const DISPLAY_ORDER: bool = Self::DISPLAY_ORDER;

    fn new_decoder() -> Self {
        Self::new()
    }

    fn want_gpu_frames(&mut self, on: bool) {
        self.want_gpu_frames(on)
    }

    fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<divax_video::DecodedFrame> {
        self.decode(es, pts)
    }
}
