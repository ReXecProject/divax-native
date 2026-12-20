//! macOS H.264 decoding: VideoToolbox, one access unit in and (at most) one
//! picture out per call, in decode order; the caller (`divax-boot`) puts them
//! in display order. On other hosts this crate is a stub that decodes nothing,
//! so the workspace still builds there.

#[cfg(target_os = "macos")]
mod decoder;
#[cfg(target_os = "macos")]
pub use decoder::HostDecoder;

#[cfg(not(target_os = "macos"))]
pub use stub::HostDecoder;

#[cfg(not(target_os = "macos"))]
mod stub {
    use divax_video::DecodedFrame;

    /// No decoder off macOS: pictures stay black.
    pub struct HostDecoder;

    impl HostDecoder {
        pub const DISPLAY_ORDER: bool = true;

        pub fn new() -> Self {
            Self
        }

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

    fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<divax_video::DecodedFrame> {
        self.decode(es, pts)
    }
}
