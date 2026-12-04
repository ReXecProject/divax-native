//! What the loader and the boot-side frontends share at run time: the driver heap (guest memory
//! for objects the system layer owns), calls back into guest code, and the program's TLS
//! template.
//!
//! There is no import dispatch here: every import stub is bound to native code
//! (`divax_native`) or linked to a bundled module's export, and an unbound one stops the run
//! with `Stop::MissingImport`.

use crate::heap::Heap;
use divax_rt::exec::{self, Stop};
use divax_rt::{Cpu, GuestMemory};
use std::sync::{Mutex, OnceLock};

/// Guest memory for objects the system layer owns (GXM render targets, sync objects, thread TLS,
/// variable stubs).
pub(crate) const DRIVER_HEAP_START: u32 = 0x8200_0000;
pub(crate) const DRIVER_HEAP_SIZE: u32 = 0x0E00_0000;

/// `size` bytes (16-aligned) from the driver heap, or 0 when it is full.
pub(crate) fn driver_alloc(size: u32) -> u32 {
    static HEAP: OnceLock<Mutex<Heap>> = OnceLock::new();
    HEAP.get_or_init(|| Mutex::new(Heap::new(DRIVER_HEAP_START, DRIVER_HEAP_SIZE)))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc(size, 16)
        .unwrap_or(0)
}

/// Address space for a guest thread's stack, from the memory-block range.
pub(crate) fn alloc_memblock_space(size: u32) -> Option<u32> {
    divax_native::memory::alloc_space(size)
}

/// Call a guest function with up to four arguments, and return its r0. The caller's own return
/// address (LR) is kept.
pub(crate) fn guest_call(cpu: &mut Cpu, mem: &mut GuestMemory, function: u32, args: &[u32]) -> u32 {
    let saved_lr = cpu.r[14];
    for (i, value) in args.iter().take(4).enumerate() {
        cpu.r[i] = *value;
    }
    cpu.r[14] = exec::RETURN_SENTINEL | 1;
    exec::call(cpu, mem, function);
    if cpu.r[15] != exec::RETURN_SENTINEL {
        exec::stop(Stop::UnexpectedReturn {
            expected: exec::RETURN_SENTINEL,
            got: cpu.r[15],
        });
    }
    cpu.r[14] = saved_lr;
    cpu.r[0]
}

/// The program's thread-local storage template: (address, initialised size, total size).
static TLS_TEMPLATE: OnceLock<(u32, u32, u32)> = OnceLock::new();

pub(crate) fn set_tls_template(address: u32, filesz: u32, memsz: u32) {
    let _ = TLS_TEMPLATE.set((address, filesz, memsz));
}

/// The program's TLS template: (address, initialised size, total size).
pub(crate) fn tls_template() -> (u32, u32, u32) {
    TLS_TEMPLATE.get().copied().unwrap_or((0, 0, 0))
}
