//! The graphics side of the GXM layer, independent of any GPU API and of guest memory:
//!
//! - [`gxp`]: the GXP shader program format (header, parameters, varyings, USSE code).
//! - [`stream`]: what one draw needs, captured from GXM state as plain data: render target,
//!   programs, vertex and index data, uniforms, textures and fixed-function state. A frame's
//!   draws form the stream a backend (the software reference, later Vulkan) executes.

pub mod gxp;
pub mod msl;
pub mod png;
pub mod raster;
pub mod stream;
pub mod texture;
pub mod usse;

/// FNV-1a over bytes: stable identities for programs and dumped data.
pub fn hash64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01B3)
    })
}
