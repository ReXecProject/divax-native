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

/// The texture cache budget every backend shares: a sixteenth of the machine's RAM, clamped
/// to [256 MiB, 1.5 GiB] — the Vita-era 256 MiB constant stays the floor on small machines
/// and gives way to the device on big ones. `DIVAX_TEXTURE_MB` overrides it outright.
/// The guest, the OS and the driver share the rest of RAM, which is why the fraction is
/// small; unified-memory parts (Apple Silicon, phones) report their whole RAM here too,
/// so the same fraction keeps the cache a modest slice of it.
pub fn texture_budget_bytes() -> usize {
    if let Some(mb) = std::env::var("DIVAX_TEXTURE_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return (mb.clamp(16, 8192) << 20) as usize;
    }
    const FLOOR: u64 = 256 << 20;
    const CEIL: u64 = 1536 << 20;
    match system_memory_bytes() {
        Some(total) => (total / 16).clamp(FLOOR, CEIL) as usize,
        None => FLOOR as usize,
    }
}

/// This machine's RAM in bytes, where the OS volunteers it. Shared by the
/// device-scaled budgets (texture cache here, guest memory pools in
/// `divax_native::memory`).
pub fn system_memory_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
        let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        return Some(kib * 1024);
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn sysctlbyname(
                name: *const std::ffi::c_char,
                oldp: *mut std::ffi::c_void,
                oldlenp: *mut usize,
                newp: *const std::ffi::c_void,
                oldlenp: *mut usize,
            ) -> std::ffi::c_int;
        }
        let mut bytes: u64 = 0;
        let mut len = std::mem::size_of_val(&bytes);
        let ok = unsafe {
            sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&raw mut bytes).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            ) == 0
        };
        return ok.then_some(bytes);
    }
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
        }
        #[repr(C)]
        struct MemoryStatusEx {
            length: u32,
            memory_load: u32,
            total_phys: u64,
            avail_phys: u64,
            total_page_file: u64,
            avail_page_file: u64,
            total_virtual: u64,
            avail_virtual: u64,
            avail_extended_virtual: u64,
        }
        let mut status = MemoryStatusEx {
            length: std::mem::size_of::<MemoryStatusEx>() as u32,
            memory_load: 0,
            total_phys: 0,
            avail_phys: 0,
            total_page_file: 0,
            avail_page_file: 0,
            total_virtual: 0,
            avail_virtual: 0,
            avail_extended_virtual: 0,
        };
        let ok = unsafe { GlobalMemoryStatusEx(&raw mut status) != 0 };
        return ok.then_some(status.total_phys);
    }
    #[allow(unreachable_code)]
    None
}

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
