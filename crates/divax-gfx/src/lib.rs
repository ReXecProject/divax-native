//! The graphics side of the GXM layer, independent of any GPU API and of guest memory:
//!
//! - [`gxp`]: the GXP shader program format (header, parameters, varyings, USSE code).
//! - [`stream`]: what one draw needs, captured from GXM state as plain data: render target,
//!   programs, vertex and index data, uniforms, textures and fixed-function state. A frame's
//!   draws form the stream a backend (the Metal or Vulkan renderer, or the
//!   software reference used in tests) executes.
//! - [`msl`] and [`wgsl`]: USSE programs as Metal Shading Language (macOS) and WGSL (compiled
//!   to SPIR-V for Vulkan on Linux).
//! - [`shader_cache`]: the shader variants seen before, compiled before the first frame.

pub mod gxp;
pub mod msl;
pub mod png;
pub mod raster;
pub mod screen;
pub mod shader_cache;
pub mod stream;
pub mod texture;
pub mod usse;
#[cfg(unix)]
pub mod video_frames;
pub mod wgsl;

/// FNV-1a over bytes: stable identities for programs and dumped data.
pub fn hash64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01B3)
    })
}

/// A fast non-cryptographic hash for change detection: four independent lanes over 8-byte
/// words, so the multiplies overlap.
pub fn fast_hash(bytes: &[u8]) -> u64 {
    const K: [u64; 4] = [
        0x9e37_79b9_7f4a_7c15,
        0xc2b2_ae3d_27d4_eb4f,
        0x1656_67b1_9e37_79f9,
        0x27d4_eb2f_1656_67c5,
    ];
    let mut lanes = K;
    let (blocks, rest) = bytes.as_chunks::<32>();
    for block in blocks {
        let (words, _) = block.as_chunks::<8>();
        for (lane, (word, k)) in lanes.iter_mut().zip(words.iter().zip(K)) {
            *lane = (*lane ^ u64::from_le_bytes(*word))
                .wrapping_mul(k)
                .rotate_left(29);
        }
    }
    let mut h = bytes.len() as u64;
    for lane in lanes {
        h = (h ^ lane).wrapping_mul(K[0]).rotate_left(31);
    }
    for (i, b) in rest.iter().enumerate() {
        h = (h ^ (u64::from(*b) << (8 * (i % 8)))).wrapping_mul(K[1]);
    }
    h ^ (h >> 32)
}

#[cfg(test)]
mod tests {
    #[test]
    fn fast_hash_sees_a_change_of_any_byte() {
        let base: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        let h = super::fast_hash(&base);
        for at in [0, 7, 8, 31, 32, 500, 991, 999] {
            let mut changed = base.clone();
            changed[at] ^= 0x10;
            assert_ne!(super::fast_hash(&changed), h, "byte {at}");
        }
    }
}
