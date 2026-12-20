//! Video pictures that stay on the GPU. A hardware decoder that can hand its pictures out as
//! DMA-BUFs publishes each one here under the guest address the game reads it from, instead of
//! copying it back into the game's memory. The capture records the picture's key in place of a
//! hash of that memory, and a renderer that imports DMA-BUFs samples the decoder's own surface:
//! no CPU pass over the pixels anywhere.
//!
//! Only used while a renderer that imports them runs ([`attach`]); until then, and for
//! anything this cannot describe, the decoder writes the game's memory as before.

use std::collections::{HashMap, VecDeque};
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// One plane of a surface: the DMA-BUF holding it (unix; unused for Vulkan-decoded
/// pictures), where it starts and its row pitch.
pub struct Plane {
    #[cfg(unix)]
    pub fd: OwnedFd,
    #[cfg(not(unix))]
    pub fd: u32,
    pub offset: u32,
    pub pitch: u32,
}

/// A decoder surface exported once, NV12: full-size luma and half-size interleaved chroma.
pub struct Surface {
    /// Unique for the process's life: what a renderer keeps its import under.
    pub id: u64,
    pub width: u32,
    pub height: u32,
    /// The DRM format modifier both planes are laid out with.
    pub modifier: u64,
    /// A Vulkan image holding this picture (`VK_KHR_video_decode_h264` decode in the
    /// renderer's own device), as raw bits; 0 when the planes below carry it.
    pub vk_image: u64,
    pub luma: Plane,
    pub chroma: Plane,
}

/// One decoded picture in a [`Surface`]. While any holder keeps it, the decoder does not
/// reuse the surface.
pub struct GpuFrame {
    pub key: u64,
    pub surface: Arc<Surface>,
    _keep: Box<dyn Send + Sync>,
}

/// Keys carry this tag in their top bits, apart from content hashes.
const TAG: u64 = 0xD1CE << 48;
/// Pictures kept findable by key: the capture's frames in flight read them later.
const RECENT: usize = 6;

static LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static REFUSED: AtomicBool = AtomicBool::new(false);
/// Pictures published, and pictures a renderer found: a game that copies its pictures some way
/// this does not follow never has them found, and goes back to the copies.
static PUBLISHED: AtomicU64 = AtomicU64::new(0);
static FOUND: AtomicU64 = AtomicU64::new(0);
/// Published pictures none of which was found before giving up.
/// Keep short so unaliased games fall back to CPU copies quickly instead of showing black frames.
const UNSEEN_LIMIT: u64 = 12;
static NEXT: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct Registry {
    at: HashMap<u32, u64>,
    recent: VecDeque<Arc<GpuFrame>>,
}

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    static R: std::sync::LazyLock<Mutex<Registry>> = std::sync::LazyLock::new(Mutex::default);
    R.lock().unwrap_or_else(|e| e.into_inner())
}

/// A renderer that imports DMA-BUFs starts ([`attach`]) and stops ([`detach`]); pictures stay
/// on the GPU while one is running and none has refused a picture ([`refuse`]).
/// `DIVAX_VIDEO_ZERO_COPY=0` keeps the copies.
pub fn attach() {
    if std::env::var_os("DIVAX_VIDEO_ZERO_COPY").is_none_or(|v| v != "0") {
        LIVE.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn detach() {
    let _ = LIVE.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
    if LIVE.load(Ordering::Relaxed) == 0 {
        clear();
    }
}

/// A renderer could not take a picture: back to the game's memory for good.
pub fn refuse() {
    REFUSED.store(true, Ordering::Relaxed);
    clear();
}

fn clear() {
    let mut r = registry();
    r.at.clear();
    r.recent.clear();
}

pub fn accepted() -> bool {
    LIVE.load(Ordering::Relaxed) > 0 && !REFUSED.load(Ordering::Relaxed)
}

/// A fresh surface id.
pub fn surface_id() -> u64 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The picture now at `address` (the luma plane the game reads); `keep` holds the decoder's
/// surface until the last holder lets go. `None` once pictures went unseen ([`UNSEEN_LIMIT`]):
/// the game's memory has to hold the pixels.
pub fn publish(address: u32, surface: Arc<Surface>, keep: Box<dyn Send + Sync>) -> Option<u64> {
    if PUBLISHED.fetch_add(1, Ordering::Relaxed) >= UNSEEN_LIMIT
        && FOUND.load(Ordering::Relaxed) == 0
    {
        eprintln!("[video] no renderer sampled the GPU pictures: copying them out instead");
        refuse();
        return None;
    }
    let key = TAG | NEXT.fetch_add(1, Ordering::Relaxed);
    let mut r = registry();
    r.at.insert(address, key);
    r.recent.push_back(Arc::new(GpuFrame {
        key,
        surface,
        _keep: keep,
    }));
    while r.recent.len() > RECENT {
        r.recent.pop_front();
    }
    Some(key)
}

/// The game's memory at `address` holds pixels again (written by the CPU path).
pub fn forget(address: u32) {
    registry().at.remove(&address);
}

/// The key of the picture published at `address`, if it is still there.
pub fn key_at(address: u32) -> Option<u64> {
    if !accepted() {
        return None;
    }
    registry().at.get(&address).copied()
}

/// The picture of `key`, while it is recent.
pub fn frame(key: u64) -> Option<Arc<GpuFrame>> {
    if key & (0xFFFF << 48) != TAG {
        return None;
    }
    let found = registry().recent.iter().find(|f| f.key == key).cloned();
    if found.is_some() {
        FOUND.fetch_add(1, Ordering::Relaxed);
    }
    found
}

/// The game copies the picture at `src` whole (`bytes` of it) to `dest`: `dest` shows the
/// same picture, and nothing needs copying. False when `src` holds no such picture.
pub fn alias(src: u32, dest: u32, bytes: u32) -> bool {
    if !accepted() {
        return false;
    }
    let mut r = registry();
    let Some(&key) = r.at.get(&src) else {
        return false;
    };
    let whole = r.recent.iter().find(|f| f.key == key).is_some_and(|f| {
        let s = &f.surface;
        let row = s.width * 3 / 2;
        let max_bytes = row * s.height;
        if bytes == max_bytes {
            return true;
        }
        // Hardware decoders pad surface height up to a 16-pixel macroblock boundary
        // (e.g. 720x408 inside a 720x416 VA-API surface). Accept whole-plane copies
        // whose row stride matches and whose height falls inside that padding window.
        s.width.is_multiple_of(2)
            && s.height >= 16
            && s.height.is_multiple_of(16)
            && bytes < max_bytes
            && bytes >= row * (s.height - 15)
            && bytes.is_multiple_of(row)
    });
    if whole {
        r.at.insert(dest, key);
    }
    whole
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface() -> Arc<Surface> {
        #[cfg(unix)]
        let fd = || OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        #[cfg(not(unix))]
        let fd = || 0u32;
        Arc::new(Surface {
            id: surface_id(),
            width: 2,
            height: 2,
            modifier: 0,
            vk_image: 0,
            luma: Plane {
                fd: fd(),
                offset: 0,
                pitch: 2,
            },
            chroma: Plane {
                fd: fd(),
                offset: 4,
                pitch: 2,
            },
        })
    }

    #[test]
    fn publishes_by_address_and_keeps_only_recent_pictures() {
        LIVE.store(1, Ordering::Relaxed);
        let s = surface();
        FOUND.store(1, Ordering::Relaxed);
        let first = publish(0x1000, s.clone(), Box::new(())).unwrap();
        assert_eq!(key_at(0x1000), Some(first));
        assert!(frame(first).is_some());
        assert!(frame(first & !TAG).is_none(), "content hashes are never pictures");
        for _ in 0..RECENT {
            publish(0x1000, s.clone(), Box::new(()));
        }
        assert!(frame(first).is_none());
        assert_ne!(key_at(0x1000), Some(first));
        let last = key_at(0x1000).unwrap();
        assert!(!alias(0x1000, 0x2000, 5), "only whole pictures");
        assert!(alias(0x1000, 0x2000, 6));
        assert_eq!(key_at(0x2000), Some(last));
        forget(0x1000);
        assert_eq!(key_at(0x1000), None);
    }

    #[test]
    fn aliases_macroblock_aligned_surface_height() {
        LIVE.store(1, Ordering::Relaxed);
        FOUND.store(1, Ordering::Relaxed);
        #[cfg(unix)]
        let fd = || OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        #[cfg(not(unix))]
        let fd = || 0u32;
        let padded = Arc::new(Surface {
            id: surface_id(),
            width: 720,
            height: 416,
            modifier: 0,
            vk_image: 0,
            luma: Plane {
                fd: fd(),
                offset: 0,
                pitch: 720,
            },
            chroma: Plane {
                fd: fd(),
                offset: 720 * 416,
                pitch: 720,
            },
        });
        let key = publish(0x97b0_0000, padded, Box::new(())).unwrap();
        assert!(alias(0x97b0_0000, 0x9265_e000, 1080 * 408));
        assert_eq!(key_at(0x9265_e000), Some(key));
        assert!(!alias(0x97b0_0000, 0x9265_f000, 1080 * 400));
        assert!(!alias(0x97b0_0000, 0x9265_f000, 1080 * 408 + 1));
    }
}
