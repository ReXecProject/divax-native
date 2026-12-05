//! Windows: not written yet. No picture is decoded, so movies show black.

use super::DecodedFrame;

pub(crate) struct HostDecoder;

impl HostDecoder {
    /// No pictures at all, so no order to keep.
    pub(crate) const DISPLAY_ORDER: bool = true;

    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn decode(&mut self, _es: &[u8], _pts: (u32, u32)) -> Option<DecodedFrame> {
        None
    }

    pub(crate) fn finish(&mut self) -> Option<DecodedFrame> {
        None
    }
}
