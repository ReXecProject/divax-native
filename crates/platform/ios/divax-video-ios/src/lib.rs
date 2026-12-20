//! iOS H.264 decoding via VideoToolbox. On other hosts this crate is a portable stub so the
//! workspace builds anywhere.

#[cfg(target_os = "ios")]
mod decoder;
#[cfg(target_os = "ios")]
pub use decoder::HostDecoder;

#[cfg(not(target_os = "ios"))]
pub use stub::HostDecoder;

#[cfg(not(target_os = "ios"))]
mod stub {
    use divax_video::DecodedFrame;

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
