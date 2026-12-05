//! The guest address space: one flat, zero-based block.
//!
//! A guest address is a `u32` and equals the offset into the block, so generated code reads and
//! writes through a single `*mut u8` base ([`GuestMemory::base`]) with no translation table —
//! 32-bit pointer semantics are preserved exactly.
//!
//! The block is one anonymous `mmap` (`VirtualAlloc` on Windows): the kernel hands out zero pages lazily, so the memory the
//! process is charged for follows what the guest actually touches, not the 4 GiB it can address.
//! (An aligned `alloc_zeroed` would not do: above malloc's own alignment it writes the zeros
//! itself, which dirties every page.) Ranges the guest frees go back to the system with
//! [`GuestMemory::release`]. Tests use small blocks.
//!
//! All accesses are little-endian (the Vita is LE) and may be unaligned: ARMv7 with SCTLR.A = 0
//! allows unaligned word/halfword accesses, and the game relies on that.

use std::io;

/// Page granularity used for sizing and aligning the block.
pub const PAGE: usize = 4096;

/// Alignment of the block's base: the host page (16 KiB on Apple Silicon), so the GPU can map the
/// whole guest space as one buffer without a copy.
pub const BASE_ALIGN: usize = 16384;

/// Set once the GPU reads guest memory in place ([`keep_released_pages`]).
static KEEP_PAGES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// From now on [`GuestMemory::release`] keeps the pages. The GPU reads the guest space in place
/// (Metal's no-copy buffer, Vulkan's imported host memory, D3D12's heap over existing memory),
/// and a driver may hold the pages it mapped: given back and touched again, the CPU would see new
/// pages and the GPU the old ones.
pub fn keep_released_pages() {
    KEEP_PAGES.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Flat guest memory. Guest address `a` maps to host pointer `base + a`.
pub struct GuestMemory {
    base: *mut u8,
    size: usize,
    /// Whether this value frees the block on drop; views share another value's block.
    owned: bool,
}

// The block is plain memory shared by the host threads that run guest threads; guest-side
// synchronisation is the guest program's own business, as on real hardware.
unsafe impl Send for GuestMemory {}
unsafe impl Sync for GuestMemory {}

impl GuestMemory {
    /// Allocate a zeroed block of at least `size` bytes (rounded up to a page).
    pub fn new(size: usize) -> io::Result<Self> {
        let size = size.max(PAGE).next_multiple_of(PAGE);
        // One page more than asked for: an access at the very end of a full guest space then stays
        // inside the allocation without a check.
        let base = map(size + BASE_ALIGN)?;
        Ok(Self {
            base,
            size,
            owned: true,
        })
    }

    /// Give the whole host pages inside `[addr, addr + len)` back to the system: they stop
    /// counting against the process, and their contents are undefined until written again. Call
    /// [`GuestMemory::reuse`] before using the range again.
    pub fn release(&self, addr: u32, len: u32) {
        if KEEP_PAGES.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        if let Some((p, n)) = self.inner_pages(addr, len) {
            // SAFETY: a page-aligned range inside the block.
            unsafe { advise(p, n, false) };
        }
    }

    /// Take back a range given up with [`GuestMemory::release`] (its contents are undefined).
    pub fn reuse(&self, addr: u32, len: u32) {
        if let Some((p, n)) = self.inner_pages(addr, len) {
            // SAFETY: a page-aligned range inside the block.
            unsafe { advise(p, n, true) };
        }
    }

    /// Set `[addr, addr + len)` to zero (bounds-checked).
    pub fn fill_zero(&mut self, addr: u32, len: u32) -> Option<()> {
        self.check(addr, len)
            .map(|p| unsafe { std::ptr::write_bytes(p, 0, len as usize) })
    }

    /// The whole host pages inside `[addr, addr + len)`.
    fn inner_pages(&self, addr: u32, len: u32) -> Option<(*mut u8, usize)> {
        let start = (addr as usize).next_multiple_of(BASE_ALIGN);
        let end = (addr as usize + len as usize).min(self.size) & !(BASE_ALIGN - 1);
        // SAFETY: start < end <= size, inside the block.
        (end > start).then(|| (unsafe { self.base.add(start) }, end - start))
    }

    /// Another handle on the same block, for a second guest thread. It never frees the block;
    /// the caller keeps the owning value alive for as long as views are in use (the process
    /// lifetime, in a real run).
    pub fn view(&self) -> Self {
        Self {
            base: self.base,
            size: self.size,
            owned: false,
        }
    }

    /// The 4 GiB guest space used by a real run.
    pub const FULL_SIZE: usize = 1 << 32;

    /// Total block size in bytes.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Host base pointer: guest address 0. Generated code indexes from this.
    pub fn base(&self) -> *mut u8 {
        self.base
    }

    /// Whether `[addr, addr + len)` lies inside the block.
    pub fn contains(&self, addr: u32, len: u32) -> bool {
        (addr as u64) + (len as u64) <= self.size as u64
    }

    /// Host pointer for a guest address. Callers must keep `addr + access_len` inside the block
    /// (checked accessors below do that for you).
    ///
    /// # Safety
    /// `addr` must be in bounds for the access the caller performs.
    #[inline(always)]
    pub unsafe fn at(&self, addr: u32) -> *mut u8 {
        unsafe { self.base.add(addr as usize) }
    }

    fn check(&self, addr: u32, len: u32) -> Option<*mut u8> {
        if self.contains(addr, len) {
            // Safety: bounds were just checked.
            Some(unsafe { self.at(addr) })
        } else {
            None
        }
    }

    pub fn read_u8(&self, addr: u32) -> Option<u8> {
        self.check(addr, 1).map(|p| unsafe { p.read() })
    }

    pub fn read_u16(&self, addr: u32) -> Option<u16> {
        self.check(addr, 2)
            .map(|p| unsafe { u16::from_le_bytes(p.cast::<[u8; 2]>().read()) })
    }

    pub fn read_u32(&self, addr: u32) -> Option<u32> {
        self.check(addr, 4)
            .map(|p| unsafe { u32::from_le_bytes(p.cast::<[u8; 4]>().read()) })
    }

    pub fn read_u64(&self, addr: u32) -> Option<u64> {
        self.check(addr, 8)
            .map(|p| unsafe { u64::from_le_bytes(p.cast::<[u8; 8]>().read()) })
    }

    pub fn write_u8(&mut self, addr: u32, value: u8) -> Option<()> {
        self.check(addr, 1).map(|p| unsafe { p.write(value) })
    }

    pub fn write_u16(&mut self, addr: u32, value: u16) -> Option<()> {
        self.check(addr, 2)
            .map(|p| unsafe { p.cast::<[u8; 2]>().write(value.to_le_bytes()) })
    }

    pub fn write_u32(&mut self, addr: u32, value: u32) -> Option<()> {
        self.check(addr, 4)
            .map(|p| unsafe { p.cast::<[u8; 4]>().write(value.to_le_bytes()) })
    }

    pub fn write_u64(&mut self, addr: u32, value: u64) -> Option<()> {
        self.check(addr, 8)
            .map(|p| unsafe { p.cast::<[u8; 8]>().write(value.to_le_bytes()) })
    }

    /// Atomically replace the `size`-byte value at `addr` (1, 2, 4 or 8) with `new` if it still
    /// equals `old`. `None` when the access is out of bounds or not naturally aligned (the base is
    /// page aligned, so guest alignment is host alignment); otherwise whether it was replaced.
    /// The host is little-endian like the guest, so native atomics see guest values directly.
    pub fn compare_exchange(&self, addr: u32, size: u32, old: u64, new: u64) -> Option<bool> {
        use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering::SeqCst};
        if !addr.is_multiple_of(size) {
            return None;
        }
        let p = self.check(addr, size)?;
        // Safety: in bounds and naturally aligned; guest memory is plain bytes that every guest
        // thread may access, which is exactly what the atomic types are for.
        let swapped = unsafe {
            match size {
                1 => AtomicU8::from_ptr(p)
                    .compare_exchange(old as u8, new as u8, SeqCst, SeqCst)
                    .is_ok(),
                2 => AtomicU16::from_ptr(p.cast())
                    .compare_exchange(old as u16, new as u16, SeqCst, SeqCst)
                    .is_ok(),
                4 => AtomicU32::from_ptr(p.cast())
                    .compare_exchange(old as u32, new as u32, SeqCst, SeqCst)
                    .is_ok(),
                _ => AtomicU64::from_ptr(p.cast())
                    .compare_exchange(old, new, SeqCst, SeqCst)
                    .is_ok(),
            }
        };
        Some(swapped)
    }

    /// Copy `src` into the guest at `addr` (bounds-checked).
    pub fn write_bytes(&mut self, addr: u32, src: &[u8]) -> Option<()> {
        self.check(addr, src.len() as u32).map(|p| unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), p, src.len());
        })
    }

    /// Copy `len` bytes inside guest memory from `src` to `dst` (bounds-checked, zero-alloc).
    pub fn copy_within(&mut self, src: u32, dst: u32, len: u32) -> Option<()> {
        let s = self.check(src, len)?.cast_const();
        let d = self.check(dst, len)?;
        // Safety: both ranges were checked and `ptr::copy` allows overlap.
        unsafe { std::ptr::copy(s, d, len as usize) };
        Some(())
    }

    /// Borrow `len` guest bytes at `addr` without copying (bounds-checked).
    pub fn slice(&self, addr: u32, len: u32) -> Option<&[u8]> {
        self.check(addr, len)
            .map(|p| unsafe { std::slice::from_raw_parts(p, len as usize) })
    }

    /// Borrow `len` guest bytes at `addr` for writing, without copying (bounds-checked).
    pub fn slice_mut(&mut self, addr: u32, len: u32) -> Option<&mut [u8]> {
        self.check(addr, len)
            .map(|p| unsafe { std::slice::from_raw_parts_mut(p, len as usize) })
    }

    /// Copy `len` guest bytes at `addr` out into a Vec (bounds-checked).
    pub fn read_bytes(&self, addr: u32, len: u32) -> Option<Vec<u8>> {
        self.check(addr, len)
            .map(|p| unsafe { std::slice::from_raw_parts(p, len as usize).to_vec() })
    }

    /// Fold the little-endian 64-bit words of a range (the last one zero-extended) without copying
    /// it. Other guest threads may be writing there meanwhile, as they may during a real read.
    pub fn fold_words<T>(
        &self,
        addr: u32,
        len: u32,
        init: T,
        mut f: impl FnMut(T, u64) -> T,
    ) -> Option<T> {
        let p = self.check(addr, len)?.cast_const();
        let (words, rest) = (len as usize / 8, len as usize % 8);
        let mut value = init;
        for i in 0..words {
            // Safety: the whole range was checked.
            value = f(value, unsafe {
                u64::from_le(p.add(i * 8).cast::<u64>().read_unaligned())
            });
        }
        if rest != 0 {
            let mut last = [0; 8];
            for (i, b) in last[..rest].iter_mut().enumerate() {
                // Safety: the whole range was checked.
                *b = unsafe { p.add(words * 8 + i).read() };
            }
            value = f(value, u64::from_le_bytes(last));
        }
        Some(value)
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        // Safety: base came from `map` with this length and is unmapped exactly once.
        unsafe { unmap(self.base, self.size + BASE_ALIGN) };
    }
}

#[cfg(unix)]
fn map(len: usize) -> io::Result<*mut u8> {
    // SAFETY: an anonymous private mapping with no address hint; checked for failure below.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    // mmap returns host-page-aligned memory: 16 KiB on Apple Silicon, at least 4 KiB elsewhere.
    debug_assert!((p as usize).is_multiple_of(PAGE));
    Ok(p.cast())
}

#[cfg(unix)]
unsafe fn unmap(p: *mut u8, len: usize) {
    // SAFETY: the caller passes a mapping from `map` of this length.
    unsafe { libc::munmap(p.cast(), len) };
}

#[cfg(target_os = "macos")]
unsafe fn advise(p: *mut u8, len: usize, reuse: bool) {
    let advice = if reuse {
        libc::MADV_FREE_REUSE
    } else {
        libc::MADV_FREE_REUSABLE
    };
    // SAFETY: the caller passes a page-aligned range inside a mapping from `map`.
    unsafe { libc::madvise(p.cast(), len, advice) };
}

#[cfg(all(unix, not(target_os = "macos")))]
unsafe fn advise(p: *mut u8, len: usize, reuse: bool) {
    if !reuse {
        // SAFETY: the caller passes a page-aligned range inside a mapping from `map`.
        unsafe { libc::madvise(p.cast(), len, libc::MADV_DONTNEED) };
    }
}

/// Windows: reserved and committed in one call. Committed pages count against the system's
/// commit limit (memory plus page file), but each is backed by a zero page only when first
/// touched, as `mmap` above. The block's 64 KiB alignment also makes it usable as a Direct3D 12
/// heap in place (`OpenExistingHeapFromAddress`), as the other systems import it.
#[cfg(windows)]
fn map(len: usize) -> io::Result<*mut u8> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    // SAFETY: a new region anywhere; checked for failure below.
    let p = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
    if p.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(p.cast())
}

#[cfg(windows)]
unsafe fn unmap(p: *mut u8, _len: usize) {
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
    // SAFETY: the caller passes the start of a region from `map`.
    unsafe { VirtualFree(p.cast(), 0, MEM_RELEASE) };
}

/// Freed guest ranges: the system may drop their pages instead of writing them to the page
/// file; the next write brings a page back (its contents are not kept, as on macOS).
#[cfg(windows)]
unsafe fn advise(p: *mut u8, len: usize, reuse: bool) {
    use windows_sys::Win32::System::Memory::{MEM_RESET, PAGE_NOACCESS, VirtualAlloc};
    if !reuse {
        // SAFETY: the caller passes a page-aligned range inside a region from `map`.
        unsafe { VirtualAlloc(p.cast(), len, MEM_RESET, PAGE_NOACCESS) };
    }
}

#[cfg(not(any(unix, windows)))]
fn map(len: usize) -> io::Result<*mut u8> {
    use std::alloc::{Layout, alloc_zeroed};
    let layout = Layout::from_size_align(len, BASE_ALIGN).expect("size overflow");
    // Safety: layout is valid; a null return is handled as an allocation failure.
    let p = unsafe { alloc_zeroed(layout) };
    if p.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::OutOfMemory,
            "guest memory allocation failed",
        ));
    }
    Ok(p)
}

#[cfg(not(any(unix, windows)))]
unsafe fn unmap(p: *mut u8, len: usize) {
    use std::alloc::{Layout, dealloc};
    let layout = Layout::from_size_align(len, BASE_ALIGN).expect("size overflow");
    // Safety: `p` came from `map` with this layout.
    unsafe { dealloc(p, layout) };
}

#[cfg(not(any(unix, windows)))]
unsafe fn advise(_: *mut u8, _: usize, _: bool) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_rounds_to_page() {
        let mem = GuestMemory::new(1).unwrap();
        assert_eq!(mem.size(), PAGE);
        let mem = GuestMemory::new(PAGE + 1).unwrap();
        assert_eq!(mem.size(), 2 * PAGE);
    }

    #[test]
    fn little_endian_round_trip() {
        let mut mem = GuestMemory::new(PAGE).unwrap();
        mem.write_u32(0x100, 0xDEAD_BEEF).unwrap();
        assert_eq!(mem.read_u32(0x100), Some(0xDEAD_BEEF));
        assert_eq!(mem.read_u8(0x100), Some(0xEF)); // LE: low byte first
        assert_eq!(mem.read_u8(0x103), Some(0xDE));
        mem.write_u16(0x200, 0x1234).unwrap();
        assert_eq!(mem.read_u16(0x200), Some(0x1234));
        assert_eq!(mem.read_bytes(0x200, 2), Some(vec![0x34, 0x12]));
    }

    #[test]
    fn unaligned_access_works() {
        let mut mem = GuestMemory::new(PAGE).unwrap();
        mem.write_u32(0x101, 0xAABB_CCDD).unwrap();
        assert_eq!(mem.read_u32(0x101), Some(0xAABB_CCDD));
        assert_eq!(mem.read_u16(0x103), Some(0xAABB));
    }

    #[test]
    fn out_of_bounds_is_none() {
        let mut mem = GuestMemory::new(PAGE).unwrap();
        assert_eq!(mem.read_u32(PAGE as u32 - 2), None);
        assert_eq!(mem.read_u8(PAGE as u32), None);
        assert!(mem.write_u32(PAGE as u32 - 4, 1).is_some());
        assert!(mem.write_u32(PAGE as u32 - 3, 1).is_none());
        assert!(!mem.contains(0xFFFF_FFFC, 8));
        assert!(mem.contains(0, PAGE as u32));
    }

    #[test]
    fn raw_base_pointer_indexes_guest_addresses() {
        let mut mem = GuestMemory::new(PAGE).unwrap();
        mem.write_u32(0x40, 0x1122_3344).unwrap();
        // Safety: 0x40 + 4 is inside the block.
        let v = unsafe { u32::from_le_bytes((mem.at(0x40) as *const [u8; 4]).read()) };
        assert_eq!(v, 0x1122_3344);
        // Safety: in bounds.
        unsafe { (mem.at(0x44) as *mut [u8; 4]).write(0x5566_7788u32.to_le_bytes()) };
        assert_eq!(mem.read_u32(0x44), Some(0x5566_7788));
    }
}
