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
    min_addr: usize,
    mapped_base: *mut u8,
    mapped_len: usize,
    /// Whether this value frees the block on drop; views share another value's block.
    owned: bool,
}

// The block is plain memory shared by the host threads that run guest threads; guest-side
// synchronisation is the guest program's own business, as on real hardware.
unsafe impl Send for GuestMemory {}
unsafe impl Sync for GuestMemory {}

/// The full guest space mapped ahead of time ([`GuestMemory::preallocate_full`]).
static PREALLOCATED: std::sync::Mutex<Option<GuestMemory>> = std::sync::Mutex::new(None);

impl GuestMemory {
    /// Allocate a zeroed block of at least `size` bytes (rounded up to a page).
    pub fn new(size: usize) -> io::Result<Self> {
        let size = size.max(PAGE).next_multiple_of(PAGE);
        if size == Self::FULL_SIZE
            && let Ok(mut slot) = PREALLOCATED.lock()
            && let Some(mem) = slot.take()
        {
            return Ok(mem);
        }
        Self::allocate(size)
    }

    /// Map the whole guest space now, before other work (Metal shader compilation on iOS)
    /// fragments the process's usable address space. The next [`GuestMemory::new`] of
    /// [`GuestMemory::FULL_SIZE`] takes this mapping instead of mapping again.
    pub fn preallocate_full() -> io::Result<()> {
        let mut slot = PREALLOCATED
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return Ok(());
        }
        *slot = Some(Self::allocate(Self::FULL_SIZE)?);
        Ok(())
    }

    fn allocate(size: usize) -> io::Result<Self> {
        // One page more than asked for: an access at the very end of a full guest space then stays
        // inside the allocation without a check.
        match map(size + BASE_ALIGN) {
            Ok(base) => Ok(Self {
                base,
                size,
                min_addr: 0,
                mapped_base: base,
                mapped_len: size + BASE_ALIGN,
                owned: true,
            }),
            Err(err) => {
                #[cfg(target_os = "ios")]
                if size == Self::FULL_SIZE
                    && let Some(compact) = Self::new_ios_compact()
                {
                    return Ok(compact);
                }
                Err(err)
            }
        }
    }

    #[cfg(any(target_os = "ios", test))]
    fn new_upper_window(upper_base: usize, span: usize) -> io::Result<Self> {
        let span = span.max(PAGE).next_multiple_of(BASE_ALIGN);
        let mapped_len = span + BASE_ALIGN;
        let mapped_base = match map(mapped_len) {
            Ok(base) => base,
            Err(normal) => {
                #[cfg(target_os = "ios")]
                {
                    match map_ios_gap(mapped_len) {
                        Ok(base) => base,
                        Err(_) => return Err(normal),
                    }
                }
                #[cfg(not(target_os = "ios"))]
                {
                    return Err(normal);
                }
            }
        };
        Ok(Self {
            base: mapped_base.wrapping_sub(upper_base),
            size: upper_base + span,
            min_addr: upper_base,
            mapped_base,
            mapped_len,
            owned: true,
        })
    }

    #[cfg(target_os = "ios")]
    fn new_ios_compact() -> Option<Self> {
        // Without `extended-virtual-addressing` (2 GB iPhone 7, sideloaded profiles), the
        // usable address space is fragmented and a single free range can be under 1 GiB.
        // The game uses Vita addresses from 0x8000_0000 upward; the driver heap (16 MiB),
        // the 752 MiB memblock range, the stack and the modules at 0xB210_0000 all live in
        // `[0x8000_0000 .. 0xB280_0000)`, which needs only ~808 MiB.
        const UPPER_BASE: usize = 0x8000_0000;
        const SPAN: usize = 0x3280_0000;
        match Self::new_upper_window(UPPER_BASE, SPAN) {
            Ok(mem) => {
                eprintln!(
                    "[memory] iOS compact guest map: 0x{:08x}..0x{:08x} ({} MiB)",
                    UPPER_BASE,
                    UPPER_BASE + SPAN,
                    SPAN >> 20
                );
                Some(mem)
            }
            Err(e) => {
                eprintln!(
                    "[memory] iOS compact guest map of {} MiB failed: {e}",
                    SPAN >> 20
                );
                None
            }
        }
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
        let start = (addr as usize).max(self.min_addr).next_multiple_of(BASE_ALIGN);
        let end = (addr as usize + len as usize).min(self.size) & !(BASE_ALIGN - 1);
        // SAFETY: start < end <= size, inside the mapped window.
        (end > start).then(|| (self.base.wrapping_add(start), end - start))
    }

    /// Another handle on the same block, for a second guest thread. It never frees the block;
    /// the caller keeps the owning value alive for as long as views are in use (the process
    /// lifetime, in a real run).
    pub fn view(&self) -> Self {
        Self {
            base: self.base,
            size: self.size,
            min_addr: self.min_addr,
            mapped_base: self.mapped_base,
            mapped_len: self.mapped_len,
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
        (addr as usize) >= self.min_addr && (addr as u64) + (len as u64) <= self.size as u64
    }

    /// Host pointer for a guest address. Callers must keep `addr + access_len` inside the block
    /// (checked accessors below do that for you).
    ///
    /// # Safety
    /// `addr` must be in bounds for the access the caller performs.
    #[inline(always)]
    pub unsafe fn at(&self, addr: u32) -> *mut u8 {
        self.base.wrapping_add(addr as usize)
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
        let p = self.check(addr, len)?;
        let n = len as usize;
        #[cfg(windows)]
        if n != 0 {
            // Pre-fault reserved UWP pages and write-watched read-only pages in user space so
            // kernel syscalls (e.g. `ReadFile`) never fail with ERROR_NOACCESS on `ProbeForWrite`.
            let mut off = 0usize;
            while off < n {
                // SAFETY: `off < n` lies inside the bounds-checked range `[addr, addr + len)`.
                unsafe { touch_writable(p.add(off)) };
                off += PAGE;
            }
            // SAFETY: `n >= 1` so `p + n - 1` lies at the last byte of the checked slice.
            unsafe { touch_writable(p.add(n - 1)) };
        }
        // SAFETY: `p..p+n` is inside the guest block and uniquely borrowed through `&mut self`.
        Some(unsafe { std::slice::from_raw_parts_mut(p, n) })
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

/// Pre-fault a writable byte inside a guest slice without altering its contents or letting LLVM
/// elide the store.
#[cfg(all(windows, target_arch = "x86_64"))]
#[inline(always)]
unsafe fn touch_writable(ptr: *mut u8) {
    // SAFETY: `ptr` is inside the bounds-checked guest block; `lock or byte ptr [ptr], 0`
    // is atomic, data-race-free, preserves every bit, and cannot be elided by LLVM.
    unsafe {
        core::arch::asm!(
            "lock or byte ptr [{p}], 0",
            p = in(reg) ptr,
            options(nostack),
        );
    }
}

#[cfg(all(windows, not(target_arch = "x86_64")))]
#[inline(always)]
unsafe fn touch_writable(ptr: *mut u8) {
    // SAFETY: `ptr` lies inside the uniquely borrowed `&mut self` guest slice.
    unsafe {
        let b = ptr.read_volatile();
        ptr.write_volatile(b);
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        // Safety: mapped_base came from `map` with `mapped_len` and is unmapped exactly once.
        unsafe { unmap(self.mapped_base, self.mapped_len) };
    }
}

/// Map `len` bytes into the largest free gap found by walking the task's VM map. iOS's
/// `mmap(NULL, ...)` placement does not always find a large hole even when one exists; an
/// explicit scan and `MAP_FIXED` into the hole makes the guest window reliable.
#[cfg(target_os = "ios")]
fn map_ios_gap(len: usize) -> io::Result<*mut u8> {
    #[repr(C)]
    struct VmBasicInfo64 {
        protection: i32,
        max_protection: i32,
        inheritance: i32,
        shared: i32,
        reserved: i32,
        offset: u64,
        behavior: i32,
        user_wired_count: u16,
        _pad: u16,
    }
    unsafe extern "C" {
        fn mach_vm_region(
            task: u32,
            address: *mut u64,
            size: *mut u64,
            flavor: i32,
            info: *mut VmBasicInfo64,
            info_count: *mut u32,
            object_name: *mut u32,
        ) -> i32;
    }
    // SAFETY: read-only task port for this process.
    let task = unsafe { libc::mach_task_self_ };
    let mut gaps: Vec<(u64, u64)> = Vec::new();
    let mut cursor = 0x1_0000_0000u64;
    let mut prev_end = cursor;
    for _ in 0..200_000 {
        let mut a = cursor;
        let mut size = 0u64;
        // SAFETY: plain `mach_vm_region` call with valid pointers.
        let mut info: VmBasicInfo64 = unsafe { std::mem::zeroed() };
        let mut count = (std::mem::size_of::<VmBasicInfo64>() / 4) as u32;
        let mut object = 0u32;
        // SAFETY: as above.
        let kr = unsafe {
            mach_vm_region(
                task,
                &mut a,
                &mut size,
                9,
                &mut info,
                &mut count,
                &mut object,
            )
        };
        if kr != 0 {
            // After the last listed region the rest of the address space may be free.
            gaps.push((prev_end, u64::MAX / 2));
            break;
        }
        if a > prev_end {
            gaps.push((prev_end, a - prev_end));
        }
        if size == 0 {
            break;
        }
        prev_end = a.saturating_add(size);
        cursor = prev_end;
    }
    gaps.sort_by_key(|g| std::cmp::Reverse(g.1));
    let align = BASE_ALIGN as u64;
    for (start, span) in gaps {
        let aligned = start.next_multiple_of(align);
        let Some(end) = aligned.checked_add(len as u64) else {
            continue;
        };
        if span != u64::MAX / 2 && end > start.saturating_add(span) {
            continue;
        }
        // SAFETY: `aligned..end` is a free gap from the VM map scan; MAP_FIXED claims it.
        let p = unsafe {
            libc::mmap(
                aligned as *mut libc::c_void,
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if p != libc::MAP_FAILED {
            eprintln!(
                "[memory] iOS compact guest map placed at host 0x{:x} ({} MiB gap)",
                p as usize,
                span >> 20
            );
            return Ok(p.cast());
        }
    }
    Err(io::Error::last_os_error())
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
    // Back large guest mappings with 2 MiB Transparent Huge Pages on Linux to cut TLB misses.
    #[cfg(target_os = "linux")]
    if len >= (2 << 20) && std::env::var_os("DIVAX_HUGEPAGES").is_none_or(|v| v != "0") {
        // SAFETY: `p` is a valid page-aligned private mapping of `len` bytes; `EINVAL` if THP is
        // disabled on this kernel is harmless.
        unsafe { libc::madvise(p, len, libc::MADV_HUGEPAGE) };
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

#[cfg(any(target_os = "macos", target_os = "ios"))]
unsafe fn advise(p: *mut u8, len: usize, reuse: bool) {
    let advice = if reuse {
        libc::MADV_FREE_REUSE
    } else {
        libc::MADV_FREE_REUSABLE
    };
    // SAFETY: the caller passes a page-aligned range inside a mapping from `map`.
    unsafe { libc::madvise(p.cast(), len, advice) };
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "ios"))))]
unsafe fn advise(p: *mut u8, len: usize, reuse: bool) {
    if !reuse {
        // SAFETY: the caller passes a page-aligned range inside a mapping from `map`.
        unsafe { libc::madvise(p.cast(), len, libc::MADV_DONTNEED) };
    }
}

/// Desktop Windows: reserved and committed in one call. Committed pages count against the
/// system's commit limit (memory plus page file), but each is backed by a zero page only when
/// first touched, as `mmap` above.
#[cfg(all(windows, not(target_vendor = "uwp")))]
fn map(len: usize) -> io::Result<*mut u8> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    // SAFETY: a new region anywhere; checked for failure below.
    let p = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
    if p.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(p.cast())
}

/// Xbox One / UWP: reserve the 4 GiB guest space with `VirtualAllocFromApp` (`MEM_RESERVE` only)
/// and commit 64 KiB chunks lazily on first access via a Vectored Exception Handler. Xbox One UWP
/// has a tight commit limit and no large page file, so committing 4 GiB up front would exhaust
/// memory; lazy commit keeps physical RAM under ~400 MiB.
#[cfg(all(windows, target_vendor = "uwp"))]
fn map(len: usize) -> io::Result<*mut u8> {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_POINTERS,
    };
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS, PAGE_READONLY,
        PAGE_READWRITE, VirtualAllocFromApp, VirtualQuery,
    };

    const CHUNK: usize = 64 * 1024;
    const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    static LAZY_START: AtomicUsize = AtomicUsize::new(0);
    static LAZY_END: AtomicUsize = AtomicUsize::new(0);
    static HANDLER: OnceLock<()> = OnceLock::new();

    unsafe extern "system" fn lazy_commit_handler(pointers: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: Windows passes a valid exception record to vectored handlers.
        let record = unsafe { &*(*pointers).ExceptionRecord };
        if record.ExceptionCode != EXCEPTION_ACCESS_VIOLATION || record.NumberParameters < 2 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let addr = record.ExceptionInformation[1];
        let start = LAZY_START.load(Ordering::Acquire);
        let end = LAZY_END.load(Ordering::Acquire);
        if start == 0 || addr < start || addr >= end {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // Only commit pages that are currently reserved (uncommitted); committed read-only pages
        // belong to `watch.rs`.
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let queried = unsafe {
            VirtualQuery(
                addr as *const _,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if queried == 0 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // Another thread may have committed this 64 KiB chunk between our fault and VirtualQuery.
        // If the page is now committed with permissions allowing this access, retry immediately.
        if mbi.State == MEM_COMMIT {
            let is_write = record.ExceptionInformation[0] == 1;
            let prot = mbi.Protect & 0xFF;
            let ok = if is_write {
                prot == PAGE_READWRITE
            } else {
                prot == PAGE_READONLY || prot == PAGE_READWRITE
            };
            return if ok {
                EXCEPTION_CONTINUE_EXECUTION
            } else {
                EXCEPTION_CONTINUE_SEARCH
            };
        }
        if mbi.State != MEM_RESERVE {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let region_start = (mbi.BaseAddress as usize).max(start);
        let region_end = (mbi.BaseAddress as usize)
            .saturating_add(mbi.RegionSize)
            .min(end);
        let chunk_base = (addr & !(CHUNK - 1)).max(region_start);
        let chunk_end = chunk_base.saturating_add(CHUNK).min(region_end);
        let chunk_len = chunk_end.saturating_sub(chunk_base);
        if chunk_len == 0 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // SAFETY: `[chunk_base, chunk_base + chunk_len)` lies inside our reserved guest block.
        let committed = unsafe {
            VirtualAllocFromApp(
                chunk_base as *const _,
                chunk_len,
                MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        if !committed.is_null() {
            EXCEPTION_CONTINUE_EXECUTION
        } else {
            EXCEPTION_CONTINUE_SEARCH
        }
    }

    // Small allocations (unit tests) commit directly; large guest spaces reserve and fault-commit.
    if len < (64 << 20) {
        let p = unsafe {
            VirtualAllocFromApp(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)
        };
        if p.is_null() {
            return Err(io::Error::last_os_error());
        }
        return Ok(p.cast());
    }
    HANDLER.get_or_init(|| {
        // SAFETY: handler only queries and commits pages inside `[LAZY_START, LAZY_END)`.
        unsafe { AddVectoredExceptionHandler(0, Some(lazy_commit_handler)) };
    });
    let p = unsafe { VirtualAllocFromApp(std::ptr::null(), len, MEM_RESERVE, PAGE_NOACCESS) };
    if p.is_null() {
        return Err(io::Error::last_os_error());
    }
    LAZY_START.store(p as usize, Ordering::Release);
    LAZY_END.store(p as usize + len, Ordering::Release);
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
#[cfg(all(windows, not(target_vendor = "uwp")))]
unsafe fn advise(p: *mut u8, len: usize, reuse: bool) {
    use windows_sys::Win32::System::Memory::{MEM_RESET, PAGE_NOACCESS, VirtualAlloc};
    if !reuse {
        // SAFETY: the caller passes a page-aligned range inside a region from `map`.
        unsafe { VirtualAlloc(p.cast(), len, MEM_RESET, PAGE_NOACCESS) };
    }
}

/// Xbox One / UWP: decommit freed guest ranges (`MEM_DECOMMIT`) so physical RAM returns to the
/// console immediately; the lazy-commit VEH re-commits on next touch.
#[cfg(all(windows, target_vendor = "uwp"))]
unsafe fn advise(p: *mut u8, len: usize, reuse: bool) {
    use windows_sys::Win32::System::Memory::{MEM_DECOMMIT, VirtualFree};
    if !reuse {
        // SAFETY: the caller passes a page-aligned range inside a region from `map`.
        unsafe { VirtualFree(p.cast(), len, MEM_DECOMMIT) };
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

    #[test]
    fn slice_mut_spans_multiple_pages_and_supports_file_read() {
        let len = PAGE * 3 + 128;
        let mut mem = GuestMemory::new(len).unwrap();
        let slice = mem.slice_mut(17, (PAGE * 2 + 53) as u32).unwrap();
        assert_eq!(slice.len(), PAGE * 2 + 53);
        slice[0] = 0xAA;
        slice[PAGE] = 0xBB;
        slice[slice.len() - 1] = 0xCC;
        assert_eq!(mem.read_u8(17), Some(0xAA));
        assert_eq!(mem.read_u8(17 + PAGE as u32), Some(0xBB));
        assert_eq!(mem.read_u8(17 + (PAGE * 2 + 52) as u32), Some(0xCC));

        #[cfg(windows)]
        {
            use std::io::Write;
            use std::os::windows::fs::FileExt;
            let path = std::env::temp_dir().join(format!(
                "divax_rt_slice_mut_{}.bin",
                std::process::id()
            ));
            let payload: Vec<u8> = (0..(PAGE * 2 + 37)).map(|i| (i % 251) as u8).collect();
            std::fs::File::create(&path)
                .unwrap()
                .write_all(&payload)
                .unwrap();
            let file = std::fs::File::open(&path).unwrap();
            let epoch = crate::watch::protect(&mem, 64, payload.len() as u32);
            let dst = mem.slice_mut(64, payload.len() as u32).unwrap();
            let read = file.seek_read(dst, 0).unwrap();
            assert_eq!(read, payload.len());
            assert_eq!(mem.read_bytes(64, payload.len() as u32).unwrap(), payload);
            if let Some(ep) = epoch {
                assert!(crate::watch::written_since(&mem, 64, payload.len() as u32, ep));
            }
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn upper_half_window_reads_and_writes_above_2gib() {
        let mut mem = GuestMemory::new_upper_window(0x8000_0000, 0x10_0000).unwrap();
        assert!(!mem.contains(0x1000, 4));
        assert!(mem.contains(0x8000_0000, 4));
        assert!(mem.contains(0x800F_FFFC, 4));
        assert!(!mem.contains(0x8010_0000, 4));
        mem.write_u32(0x8000_1234, 0xCAFE_BABE).unwrap();
        assert_eq!(mem.read_u32(0x8000_1234), Some(0xCAFE_BABE));
    }
}
