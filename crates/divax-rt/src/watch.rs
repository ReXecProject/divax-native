//! Write tracking for guest memory, so that data which seldom changes (textures, static vertex
//! buffers) need not be hashed every frame to find out whether it did.
//!
//! [`protect`] makes the host pages under a range read-only and returns an epoch. A write by any
//! guest thread or native call then faults; the handler counts the write against the page and makes
//! it writable again, and the store goes through. [`written_since`] then tells whether a range was
//! written after an epoch. All writes to guest memory happen in user space (file reads land in a
//! host buffer first, the renderer works on copies), so none reach the kernel as `EFAULT`.
//!
//! Faults outside the guest block go to the handler that was installed before (Rust's stack
//! overflow guard among them).

use crate::memory::GuestMemory;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Host pages the 4 GiB guest space can span (16 KiB pages on Apple Silicon, so at most 256 Ki;
/// sized for 4 KiB pages to be safe elsewhere).
const MAX_PAGES: usize = (1 << 32) / 4096 + 2;

static EPOCH: AtomicU64 = AtomicU64::new(1);
/// The epoch of the last write that faulted on each host page; 0 = none.
static PAGE_WRITTEN: [AtomicU64; MAX_PAGES] = [const { AtomicU64::new(0) }; MAX_PAGES];
/// The guest block: first host page (address), page size, and the end of the block.
static FIRST_PAGE: AtomicUsize = AtomicUsize::new(0);
static PAGE_SIZE: AtomicUsize = AtomicUsize::new(0);
static BLOCK_END: AtomicUsize = AtomicUsize::new(0);
static INSTALLED: OnceLock<bool> = OnceLock::new();

/// Whether tracking is available (the handler installed). `DIVAX_NO_WRITE_WATCH=1` turns it off.
pub fn enabled(mem: &GuestMemory) -> bool {
    *INSTALLED.get_or_init(|| {
        if std::env::var_os("DIVAX_NO_WRITE_WATCH").is_some_and(|v| v != "0") {
            return false;
        }
        imp::install(mem)
    })
}

/// The host pages `[addr, addr + len)` touches, as indices; `None` if part of it cannot be
/// tracked (outside the whole pages of the block).
fn pages(mem: &GuestMemory, addr: u32, len: u32) -> Option<std::ops::Range<usize>> {
    let page = PAGE_SIZE.load(Ordering::Relaxed);
    if page == 0 || len == 0 || !mem.contains(addr, len) {
        return None;
    }
    let first = FIRST_PAGE.load(Ordering::Relaxed);
    let start = mem.base() as usize + addr as usize;
    let end = start + len as usize;
    if start < first || end > BLOCK_END.load(Ordering::Relaxed) {
        return None;
    }
    let (lo, hi) = ((start - first) / page, (end - first).div_ceil(page));
    (lo < hi && hi <= MAX_PAGES).then_some(lo..hi)
}

/// Make the pages under `[addr, addr + len)` read-only and return the epoch to pass to
/// [`written_since`]. `None` when tracking is off. Call it *before* reading the data whose
/// freshness it is to vouch for: a write between the read and the protection would be missed.
pub fn protect(mem: &GuestMemory, addr: u32, len: u32) -> Option<u64> {
    if !enabled(mem) {
        return None;
    }
    let range = pages(mem, addr, len)?;
    let epoch = EPOCH.load(Ordering::Acquire);
    imp::protect(range)?;
    Some(epoch)
}

/// Whether any page under `[addr, addr + len)` was written after `epoch` (from [`protect`]).
pub fn written_since(mem: &GuestMemory, addr: u32, len: u32, epoch: u64) -> bool {
    let Some(range) = pages(mem, addr, len) else {
        return true;
    };
    PAGE_WRITTEN[range]
        .iter()
        .any(|w| w.load(Ordering::Acquire) >= epoch)
}

/// Note a write on the page holding host address `at`; `false` if it is not in the guest block.
fn on_write(at: usize) -> Option<usize> {
    let first = FIRST_PAGE.load(Ordering::Relaxed);
    if at < first || at >= BLOCK_END.load(Ordering::Relaxed) {
        return None;
    }
    let page = PAGE_SIZE.load(Ordering::Relaxed);
    let index = (at - first) / page;
    let epoch = EPOCH.fetch_add(1, Ordering::AcqRel);
    PAGE_WRITTEN.get(index)?.store(epoch, Ordering::Release);
    Some(first + index * page)
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::mem::MaybeUninit;

    static OLD_SEGV: OnceLock<libc::sigaction> = OnceLock::new();
    static OLD_BUS: OnceLock<libc::sigaction> = OnceLock::new();

    pub(super) fn install(mem: &GuestMemory) -> bool {
        // SAFETY: sysconf has no preconditions.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(0);
        if page == 0 || !page.is_power_of_two() {
            return false;
        }
        let base = mem.base() as usize;
        let first = base.next_multiple_of(page);
        let end = (base + mem.size()) & !(page - 1);
        if end <= first || (end - first) / page > MAX_PAGES {
            return false;
        }
        FIRST_PAGE.store(first, Ordering::Relaxed);
        BLOCK_END.store(end, Ordering::Relaxed);
        PAGE_SIZE.store(page, Ordering::Release);
        for (sig, old) in [(libc::SIGSEGV, &OLD_SEGV), (libc::SIGBUS, &OLD_BUS)] {
            // SAFETY: a zeroed sigaction is a valid value to fill in; the handler is
            // async-signal-safe (atomics and mprotect only).
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = handler as *const () as usize;
                action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
                libc::sigemptyset(&mut action.sa_mask);
                let mut previous = MaybeUninit::<libc::sigaction>::zeroed();
                if libc::sigaction(sig, &action, previous.as_mut_ptr()) != 0 {
                    return false;
                }
                let _ = old.set(previous.assume_init());
            }
        }
        true
    }

    pub(super) fn protect(range: std::ops::Range<usize>) -> Option<()> {
        let page = PAGE_SIZE.load(Ordering::Relaxed);
        let at = FIRST_PAGE.load(Ordering::Relaxed) + range.start * page;
        let len = range.len() * page;
        // SAFETY: the pages lie inside the guest block, which stays mapped for the process.
        let ok = unsafe { libc::mprotect(at as *mut libc::c_void, len, libc::PROT_READ) } == 0;
        ok.then_some(())
    }

    extern "C" fn handler(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
        // SAFETY: the kernel passes a valid siginfo for SA_SIGINFO handlers.
        let at = unsafe { (*info).si_addr() } as usize;
        if let Some(page) = on_write(at) {
            let size = PAGE_SIZE.load(Ordering::Relaxed);
            // SAFETY: the page is in the guest block; making it writable again lets the store retry.
            let ok = unsafe {
                libc::mprotect(
                    page as *mut libc::c_void,
                    size,
                    libc::PROT_READ | libc::PROT_WRITE,
                )
            } == 0;
            if ok {
                return;
            }
        }
        let old = if sig == libc::SIGBUS {
            &OLD_BUS
        } else {
            &OLD_SEGV
        };
        // SAFETY: hands the fault to whoever had it before, as the kernel would have.
        unsafe {
            match old.get() {
                Some(old) if old.sa_flags & libc::SA_SIGINFO != 0 && old.sa_sigaction > 1 => {
                    let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                        std::mem::transmute(old.sa_sigaction);
                    f(sig, info, ctx);
                }
                Some(old) if old.sa_sigaction > 1 => {
                    let f: extern "C" fn(libc::c_int) = std::mem::transmute(old.sa_sigaction);
                    f(sig);
                }
                _ => {
                    // Default action: restore it and return, so the access faults again and the
                    // process stops as it would have.
                    let mut action: libc::sigaction = std::mem::zeroed();
                    action.sa_sigaction = libc::SIG_DFL;
                    libc::sigaction(sig, &action, std::ptr::null_mut());
                }
            }
        }
    }
}

/// Windows: a vectored exception handler, first in line, takes a write to a read-only guest page,
/// notes it and makes the page writable again; `EXCEPTION_CONTINUE_EXECUTION` retries the store.
/// Any other fault goes on to the handlers after it (Rust's stack overflow guard among them).
#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_POINTERS,
    };
    #[cfg(not(target_vendor = "uwp"))]
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    #[cfg(target_vendor = "uwp")]
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE, VirtualProtectFromApp,
        VirtualQuery,
    };
    use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};

    #[inline]
    unsafe fn protect_pages(at: *const core::ffi::c_void, len: usize, prot: u32, old: &mut u32) -> i32 {
        #[cfg(target_vendor = "uwp")]
        unsafe {
            VirtualProtectFromApp(at, len, prot, old)
        }
        #[cfg(not(target_vendor = "uwp"))]
        unsafe {
            VirtualProtect(at, len, prot, old)
        }
    }

    const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
    /// `ExceptionInformation[0]` of an access violation: 1 = the access was a write.
    const WRITE: usize = 1;

    pub(super) fn install(mem: &GuestMemory) -> bool {
        // SAFETY: GetSystemInfo fills in the struct it is given.
        let page = unsafe {
            let mut info: SYSTEM_INFO = std::mem::zeroed();
            GetSystemInfo(&mut info);
            info.dwPageSize as usize
        };
        if page == 0 || !page.is_power_of_two() {
            return false;
        }
        let base = mem.base() as usize;
        let first = base.next_multiple_of(page);
        let end = (base + mem.size()) & !(page - 1);
        if end <= first || (end - first) / page > MAX_PAGES {
            return false;
        }
        FIRST_PAGE.store(first, Ordering::Relaxed);
        BLOCK_END.store(end, Ordering::Relaxed);
        PAGE_SIZE.store(page, Ordering::Release);
        // SAFETY: the handler only reads the exception record and calls VirtualProtect.
        !unsafe { AddVectoredExceptionHandler(1, Some(handler)) }.is_null()
    }

    pub(super) fn protect(range: std::ops::Range<usize>) -> Option<()> {
        let page = PAGE_SIZE.load(Ordering::Relaxed);
        let at = FIRST_PAGE.load(Ordering::Relaxed) + range.start * page;
        let mut old = 0;
        // SAFETY: the pages lie inside the guest block, which stays reserved for the process.
        let ok = unsafe { protect_pages(at as *const _, range.len() * page, PAGE_READONLY, &mut old) };
        (ok != 0).then_some(())
    }

    unsafe extern "system" fn handler(pointers: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: Windows passes a valid record to vectored handlers.
        let record = unsafe { &*(*pointers).ExceptionRecord };
        let code: NTSTATUS = record.ExceptionCode;
        if code != EXCEPTION_ACCESS_VIOLATION
            || record.NumberParameters < 2
            || record.ExceptionInformation[0] != WRITE
        {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let fault_addr = record.ExceptionInformation[1];
        #[cfg(target_vendor = "uwp")]
        {
            // Let `memory.rs`'s lazy-commit VEH handle uncommitted (`MEM_RESERVE`) pages first.
            let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            let queried = unsafe {
                VirtualQuery(
                    fault_addr as *const _,
                    &mut mbi,
                    std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            if queried == 0 || mbi.State != MEM_COMMIT {
                return EXCEPTION_CONTINUE_SEARCH;
            }
        }
        let Some(page) = on_write(fault_addr) else {
            return EXCEPTION_CONTINUE_SEARCH;
        };
        let mut old = 0;
        // SAFETY: the page is in the guest block; making it writable again lets the store retry.
        let ok = unsafe {
            protect_pages(page as *const _, PAGE_SIZE.load(Ordering::Relaxed), PAGE_READWRITE, &mut old)
        };
        if ok != 0 {
            EXCEPTION_CONTINUE_EXECUTION
        } else {
            EXCEPTION_CONTINUE_SEARCH
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::*;
    pub(super) fn install(_: &GuestMemory) -> bool {
        false
    }
    pub(super) fn protect(_: std::ops::Range<usize>) -> Option<()> {
        None
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;

    #[test]
    fn a_write_to_a_protected_range_is_seen_and_goes_through() {
        let mut mem = GuestMemory::new(1 << 20).unwrap();
        let page = 1 << 16; // a 64 KiB range covers whole host pages on any host
        assert!(enabled(&mem));
        let epoch = protect(&mem, page, page).expect("tracking on");
        assert!(!written_since(&mem, page, page, epoch));
        // A store as generated code does it: straight through the base pointer.
        unsafe { mem.at(page + 100).write_volatile(7) };
        assert_eq!(mem.read_u8(page + 100), Some(7));
        assert!(written_since(&mem, page, page, epoch));
        // Untouched ranges stay clean, and writes go through without faulting again.
        let other = protect(&mem, 4 * page, page).unwrap();
        mem.write_bytes(page + 200, &[1, 2, 3]).unwrap();
        assert!(!written_since(&mem, 4 * page, page, other));
        // Windows: a file read lands in a watched range, and counts as a write.
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let path = std::env::temp_dir().join(format!("divax-watch-{}", std::process::id()));
            let payload: Vec<u8> = (0..page).map(|i| (i % 251) as u8).collect();
            std::fs::write(&path, &payload).unwrap();
            let file = std::fs::File::open(&path).unwrap();
            let epoch = protect(&mem, 8 * page, page).unwrap();
            let dst = mem.slice_mut(8 * page, page).unwrap();
            assert_eq!(file.seek_read(dst, 0).unwrap(), payload.len());
            assert_eq!(mem.read_bytes(8 * page, page).unwrap(), payload);
            assert!(written_since(&mem, 8 * page, page, epoch));
            drop(file);
            let _ = std::fs::remove_file(path);
        }
    }
}
