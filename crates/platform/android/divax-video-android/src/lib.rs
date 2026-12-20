//! Android H.264 decoding: MediaCodec through `libmediandk.so`. On other
//! hosts this crate is a stub that decodes nothing, so the workspace still
//! builds there.

#[cfg(target_os = "android")]
mod decoder;
#[cfg(target_os = "android")]
pub use decoder::HostDecoder;

#[cfg(not(target_os = "android"))]
pub use stub::HostDecoder;

#[cfg(not(target_os = "android"))]
mod stub {
    use divax_video::DecodedFrame;

    /// No decoder off Android: pictures stay black.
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
