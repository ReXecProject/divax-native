//! High-level implementations of the imports the game calls.
//!
//! Each handler takes the guest's arguments from r0–r3 and then the stack, as the real library
//! function would (AAPCS), and leaves its result in r0 (r0:r1 for 64-bit values). Handlers are
//! registered by **name**; the module's import table and the NID database map names to the NIDs
//! the stubs carry. The list grows as runs report the next missing import.

use crate::heap::Heap;
use crate::{apputil, audio, devices as dev, gxm, io, jpeg, kernel, modules, ngs, rtc, ult, video};
use divax_rt::exec::{self, Hle, Program, Stop};
use divax_rt::{Cpu, GuestMemory};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// libc's own heap (used only when the game does not replace the allocator).
pub const HEAP_START: u32 = 0x8200_0000;
pub const HEAP_SIZE: u32 = 0x0E00_0000;
/// Kernel memory blocks, below the main thread's stack.
pub const MEMBLOCK_START: u32 = 0x9000_0000;
pub const MEMBLOCK_SIZE: u32 = 0x2F00_0000;

/// State the HLE layer keeps between calls.
struct State {
    heap: Heap,
    /// Per-process errno cell (allocated on first use).
    errno: Option<u32>,
    /// Registered `atexit` destructors, most recent last: (function, argument).
    atexit: Vec<(u32, u32)>,
    rand: u32,
    /// The game's own allocator from `sceLibcParam.malloc_replace`, if it has one: malloc, free,
    /// calloc, realloc, memalign.
    malloc_replace: Option<MallocReplace>,
    /// Address space for kernel memory blocks, and the live blocks by UID: (base, size, name).
    memblock_space: Heap,
    memblocks: std::collections::HashMap<u32, (u32, u32, String)>,
    next_uid: u32,
}

/// The functions of `SceLibcMallocReplace` libc's allocation calls go to.
#[derive(Clone, Copy, Debug)]
pub struct MallocReplace {
    pub malloc: u32,
    pub free: u32,
    pub calloc: u32,
    pub realloc: u32,
    pub memalign: u32,
}

/// Route libc's allocation functions to the game's own allocator.
pub fn set_malloc_replace(replace: MallocReplace) {
    state().malloc_replace = Some(replace);
}

fn replaced() -> Option<MallocReplace> {
    state().malloc_replace
}

/// `int sceDbgAssertionHandler(const char *file, int line, bool stop, const char *component,
/// const char *format, ...)`: reported, and the guest goes on.
fn dbg_assertion(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (file, line) = (cpu.r[0], cpu.r[1]);
    let format = arg(cpu, mem, 4);
    let file = String::from_utf8_lossy(&cstr(cpu, mem, file, 256)).into_owned();
    let message = String::from_utf8_lossy(&cstr(cpu, mem, format, 256)).into_owned();
    eprintln!("[assert] {file}:{line}: {message}");
    cpu.r[0] = 0;
}

/// `int sceFiosOverlayResolveWithRangeSync02(SceUID pid, int flag, const char *in, opt *opt)`:
/// no overlays are installed, so the path resolves to itself (as in Vita3K): copied to
/// `opt->out_path` (opt+0) up to `opt->max_path` (opt+4) bytes.
fn fios_overlay_resolve(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (input, opt) = (cpu.r[2], cpu.r[3]);
    let out = read_u32(cpu, mem, opt);
    let max = read_u32(cpu, mem, opt + 4);
    let mut path = cstr(cpu, mem, input, max.max(1));
    path.truncate(max.saturating_sub(1) as usize);
    path.push(0);
    write(cpu, mem, out, &path);
    cpu.r[0] = 0;
}

/// `int sceFiosOverlayGetList02(SceUID pid, unsigned minOrder, unsigned maxOrder, SceFiosOverlayID
/// *ids, unsigned maxIds, unsigned *count)`: an empty list.
fn fios_overlay_none(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let count = arg(cpu, mem, 5);
    if count != 0 {
        write_u32(cpu, mem, count, 0);
    }
    cpu.r[0] = 0;
}

/// `SceUID sceKernelFindMemBlockByAddr(const void *addr, SceSize size)`.
fn find_mem_block_by_addr(cpu: &mut Cpu, _: &mut GuestMemory) {
    let addr = cpu.r[0];
    let found = state()
        .memblocks
        .iter()
        .find(|(_, (base, size, _))| (*base..base.wrapping_add(*size)).contains(&addr))
        .map(|(uid, _)| *uid);
    cpu.r[0] = found.unwrap_or(0x8002_0D0C); // SCE_KERNEL_ERROR_BLOCK_ERROR
}

/// `void *sceClibMemcpy_safe(void *dst, const void *src, SceSize n)`: a copy that allows the
/// ranges to overlap.
fn memmove_safe(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (dst, src, n) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let bytes = read(cpu, mem, src, n);
    write(cpu, mem, dst, &bytes);
    ret(cpu, dst);
}

/// Guest memory for objects the system libraries own (GXM's render targets, sync objects, ...).
pub fn driver_alloc(size: u32) -> u32 {
    state().heap.alloc(size, 16).unwrap_or(0)
}

/// Call a guest function from a handler with up to four arguments, and return its r0. The
/// handler's own return address (LR) is kept, since the import returns through it afterwards.
pub fn guest_call(cpu: &mut Cpu, mem: &mut GuestMemory, function: u32, args: &[u32]) -> u32 {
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

fn state() -> MutexGuard<'static, State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE
        .get_or_init(|| {
            Mutex::new(State {
                heap: Heap::new(HEAP_START, HEAP_SIZE),
                errno: None,
                atexit: Vec::new(),
                rand: 1,
                malloc_replace: None,
                memblock_space: Heap::new(MEMBLOCK_START, MEMBLOCK_SIZE),
                memblocks: std::collections::HashMap::new(),
                next_uid: 0x0001_0001,
            })
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

// ---- calling convention and memory helpers ---------------------------------------------------

/// The `i`-th 32-bit argument: r0–r3, then the stack.
pub fn arg(cpu: &mut Cpu, mem: &GuestMemory, i: usize) -> u32 {
    if i < 4 {
        cpu.r[i]
    } else {
        let at = cpu.r[13].wrapping_add(4 * (i as u32 - 4));
        mem.read_u32(at).unwrap_or_else(|| fault(cpu, at))
    }
}

fn ret(cpu: &mut Cpu, value: u32) {
    cpu.r[0] = value;
}

fn fault(cpu: &mut Cpu, addr: u32) -> ! {
    exec::stop(Stop::Fault {
        at: cpu.r[14] & !1,
        addr,
    })
}

/// A guest word, or a guest fault.
pub fn read_u32(cpu: &mut Cpu, mem: &GuestMemory, addr: u32) -> u32 {
    mem.read_u32(addr).unwrap_or_else(|| fault(cpu, addr))
}

pub fn write_u32(cpu: &mut Cpu, mem: &mut GuestMemory, addr: u32, value: u32) {
    if mem.write_u32(addr, value).is_none() {
        fault(cpu, addr)
    }
}

pub fn read(cpu: &mut Cpu, mem: &GuestMemory, addr: u32, len: u32) -> Vec<u8> {
    if len == 0 {
        return Vec::new();
    }
    mem.read_bytes(addr, len)
        .unwrap_or_else(|| fault(cpu, addr))
}

pub fn write(cpu: &mut Cpu, mem: &mut GuestMemory, addr: u32, bytes: &[u8]) {
    if !bytes.is_empty() && mem.write_bytes(addr, bytes).is_none() {
        fault(cpu, addr)
    }
}

/// A NUL-terminated guest string (without the NUL), at most `limit` bytes.
pub fn cstr(cpu: &mut Cpu, mem: &GuestMemory, addr: u32, limit: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = addr;
    while (out.len() as u32) < limit {
        let byte = mem.read_u8(at).unwrap_or_else(|| fault(cpu, at));
        if byte == 0 {
            break;
        }
        out.push(byte);
        at = at.wrapping_add(1);
    }
    out
}

// ---- heap ----------------------------------------------------------------------------------

fn malloc(cpu: &mut Cpu, mem: &mut GuestMemory) {
    if let Some(r) = replaced() {
        let args = [cpu.r[0]];
        let block = guest_call(cpu, mem, r.malloc, &args);
        return ret(cpu, block);
    }
    let size = cpu.r[0];
    let block = state().heap.alloc(size, 16).unwrap_or(0);
    ret(cpu, block);
}

fn free(cpu: &mut Cpu, mem: &mut GuestMemory) {
    if let Some(r) = replaced() {
        let args = [cpu.r[0]];
        guest_call(cpu, mem, r.free, &args);
        return;
    }
    let block = cpu.r[0];
    if block != 0 {
        state().heap.free(block);
    }
}

fn calloc(cpu: &mut Cpu, mem: &mut GuestMemory) {
    if let Some(r) = replaced() {
        let args = [cpu.r[0], cpu.r[1]];
        let block = guest_call(cpu, mem, r.calloc, &args);
        return ret(cpu, block);
    }
    let total = cpu.r[0].checked_mul(cpu.r[1]);
    let block = total.and_then(|t| state().heap.alloc(t, 16)).unwrap_or(0);
    if block != 0 {
        let size = state().heap.size_of(block).unwrap_or(0);
        write(cpu, mem, block, &vec![0; size as usize]);
    }
    ret(cpu, block);
}

fn memalign(cpu: &mut Cpu, mem: &mut GuestMemory) {
    if let Some(r) = replaced() {
        let args = [cpu.r[0], cpu.r[1]];
        let block = guest_call(cpu, mem, r.memalign, &args);
        return ret(cpu, block);
    }
    let (align, size) = (cpu.r[0], cpu.r[1]);
    let block = if align.is_power_of_two() {
        state().heap.alloc(size, align).unwrap_or(0)
    } else {
        0
    };
    ret(cpu, block);
}

fn realloc(cpu: &mut Cpu, mem: &mut GuestMemory) {
    if let Some(r) = replaced() {
        let args = [cpu.r[0], cpu.r[1]];
        let block = guest_call(cpu, mem, r.realloc, &args);
        return ret(cpu, block);
    }
    let (old, size) = (cpu.r[0], cpu.r[1]);
    if old == 0 {
        return malloc_into(cpu, size);
    }
    if size == 0 {
        state().heap.free(old);
        return ret(cpu, 0);
    }
    let old_size = state().heap.size_of(old).unwrap_or(0);
    let new = state().heap.alloc(size, 16).unwrap_or(0);
    if new != 0 {
        let keep = read(cpu, mem, old, old_size.min(size));
        write(cpu, mem, new, &keep);
        state().heap.free(old);
    }
    ret(cpu, new);
}

fn malloc_into(cpu: &mut Cpu, size: u32) {
    let block = state().heap.alloc(size, 16).unwrap_or(0);
    ret(cpu, block);
}

// ---- memory and strings -----------------------------------------------------------------------

fn memcpy(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (dst, src, n) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let bytes = read(cpu, mem, src, n);
    write(cpu, mem, dst, &bytes);
    ret(cpu, dst);
}

fn memset(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (dst, value, n) = (cpu.r[0], cpu.r[1] as u8, cpu.r[2]);
    write(cpu, mem, dst, &vec![value; n as usize]);
    ret(cpu, dst);
}

fn memcmp(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (a, b, n) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let (x, y) = (read(cpu, mem, a, n), read(cpu, mem, b, n));
    let result = x
        .iter()
        .zip(&y)
        .find(|(p, q)| p != q)
        .map_or(0, |(p, q)| i32::from(*p) - i32::from(*q));
    ret(cpu, result as u32);
}

fn memchr(cpu: &mut Cpu, mem: &mut GuestMemory) {
    // Scanned in pieces: callers pass n = SIZE_MAX to mean "until found" (strlen through memchr).
    let (s, c, n) = (cpu.r[0], cpu.r[1] as u8, cpu.r[2]);
    let mut done = 0u32;
    while done < n {
        let at = s.wrapping_add(done);
        let len = (n - done).min(0x1000 - (at & 0xFFF));
        let bytes = read(cpu, mem, at, len);
        if let Some(i) = bytes.iter().position(|b| *b == c) {
            ret(cpu, at + i as u32);
            return;
        }
        done += len;
    }
    ret(cpu, 0);
}

/// The program's thread-local storage template: (address, initialised size, total size).
static TLS_TEMPLATE: OnceLock<(u32, u32, u32)> = OnceLock::new();

pub fn set_tls_template(address: u32, filesz: u32, memsz: u32) {
    let _ = TLS_TEMPLATE.set((address, filesz, memsz));
}

/// The program's TLS template: (address, initialised size, total size).
pub fn tls_template() -> (u32, u32, u32) {
    TLS_TEMPLATE.get().copied().unwrap_or((0, 0, 0))
}

/// `void *__tls_get_addr(tls_index *ti)`: ti is { module, offset }; each thread gets its copy
/// of the template on first use.
fn tls_get_addr(cpu: &mut Cpu, mem: &mut GuestMemory) {
    thread_local! {
        static BLOCK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    let ti = cpu.r[0];
    let offset = read_u32(cpu, mem, ti + 4);
    let (template, filesz, memsz) = TLS_TEMPLATE.get().copied().unwrap_or((0, 0, 0));
    let block = BLOCK.with(|b| b.get());
    let block = if block != 0 {
        block
    } else {
        let size = memsz.max(16);
        let block = driver_alloc(size);
        let mut bytes = vec![0u8; size as usize];
        if filesz != 0 {
            bytes[..filesz as usize].copy_from_slice(&read(cpu, mem, template, filesz));
        }
        write(cpu, mem, block, &bytes);
        BLOCK.with(|b| b.set(block));
        block
    };
    ret(cpu, block + offset);
}

fn strlen(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let s = cpu.r[0];
    let len = cstr(cpu, mem, s, u32::MAX).len() as u32;
    ret(cpu, len);
}

fn strcpy(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (dst, src) = (cpu.r[0], cpu.r[1]);
    let mut bytes = cstr(cpu, mem, src, u32::MAX);
    bytes.push(0);
    write(cpu, mem, dst, &bytes);
    ret(cpu, dst);
}

fn strncpy(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (dst, src, n) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let mut bytes = cstr(cpu, mem, src, n);
    bytes.resize(n as usize, 0); // pads with NULs, does not terminate if src is long
    write(cpu, mem, dst, &bytes);
    ret(cpu, dst);
}

fn strcat(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (dst, src) = (cpu.r[0], cpu.r[1]);
    let end = dst + cstr(cpu, mem, dst, u32::MAX).len() as u32;
    let mut bytes = cstr(cpu, mem, src, u32::MAX);
    bytes.push(0);
    write(cpu, mem, end, &bytes);
    ret(cpu, dst);
}

fn strncat(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (dst, src, n) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let end = dst + cstr(cpu, mem, dst, u32::MAX).len() as u32;
    let mut bytes = cstr(cpu, mem, src, n);
    bytes.push(0);
    write(cpu, mem, end, &bytes);
    ret(cpu, dst);
}

fn compare(a: &[u8], b: &[u8]) -> u32 {
    // C compares as unsigned char, including the terminating NUL.
    let x = a.iter().copied().chain(std::iter::once(0));
    let y = b.iter().copied().chain(std::iter::once(0));
    x.zip(y)
        .find(|(p, q)| p != q)
        .map_or(0, |(p, q)| (i32::from(p) - i32::from(q)) as u32)
}

fn strcmp(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (a, b) = (cpu.r[0], cpu.r[1]);
    let (x, y) = (cstr(cpu, mem, a, u32::MAX), cstr(cpu, mem, b, u32::MAX));
    ret(cpu, compare(&x, &y));
}

fn strncmp(cpu: &mut Cpu, mem: &mut GuestMemory) {
    // At most n characters, as unsigned char, stopping at the first difference or NUL.
    let (a, b, n) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let mut result = 0u32;
    for i in 0..n {
        let x = mem
            .read_u8(a.wrapping_add(i))
            .unwrap_or_else(|| fault(cpu, a + i));
        let y = mem
            .read_u8(b.wrapping_add(i))
            .unwrap_or_else(|| fault(cpu, b + i));
        if x != y {
            result = (i32::from(x) - i32::from(y)) as u32;
            break;
        }
        if x == 0 {
            break;
        }
    }
    ret(cpu, result);
}

fn strchr(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (s, c) = (cpu.r[0], cpu.r[1] as u8);
    let bytes = cstr(cpu, mem, s, u32::MAX);
    let found = if c == 0 {
        s + bytes.len() as u32
    } else {
        bytes
            .iter()
            .position(|b| *b == c)
            .map_or(0, |i| s + i as u32)
    };
    ret(cpu, found);
}

fn strrchr(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (s, c) = (cpu.r[0], cpu.r[1] as u8);
    let bytes = cstr(cpu, mem, s, u32::MAX);
    let found = if c == 0 {
        s + bytes.len() as u32
    } else {
        bytes
            .iter()
            .rposition(|b| *b == c)
            .map_or(0, |i| s + i as u32)
    };
    ret(cpu, found);
}

fn strstr(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (s, needle) = (cpu.r[0], cpu.r[1]);
    let (hay, pat) = (
        cstr(cpu, mem, s, u32::MAX),
        cstr(cpu, mem, needle, u32::MAX),
    );
    let found = if pat.is_empty() {
        s
    } else {
        hay.windows(pat.len())
            .position(|w| w == pat.as_slice())
            .map_or(0, |i| s + i as u32)
    };
    ret(cpu, found);
}

// ---- C and C++ runtime ----------------------------------------------------------------------

/// `int __cxa_guard_acquire(guard *)`: 1 if the caller must run the initialiser.
fn cxa_guard_acquire(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let guard = cpu.r[0];
    let value = mem.read_u32(guard).unwrap_or_else(|| fault(cpu, guard));
    ret(cpu, u32::from(value & 1 == 0));
}

fn cxa_guard_release(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let guard = cpu.r[0];
    if mem.write_u32(guard, 1).is_none() {
        fault(cpu, guard)
    }
}

/// `__aeabi_atexit(object, destructor, dso)` and `__cxa_atexit(destructor, object, dso)`: the
/// destructors run at exit, which this run does not reach yet; they are only recorded.
fn aeabi_atexit(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (object, destructor) = (cpu.r[0], cpu.r[1]);
    state().atexit.push((destructor, object));
    ret(cpu, 0);
}

fn cxa_atexit(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (destructor, object) = (cpu.r[0], cpu.r[1]);
    state().atexit.push((destructor, object));
    ret(cpu, 0);
}

fn nothing(_: &mut Cpu, _: &mut GuestMemory) {}

pub fn zero(cpu: &mut Cpu, _: &mut GuestMemory) {
    ret(cpu, 0);
}

/// `int *_sceLibcErrnoLoc(void)`.
fn errno_loc(cpu: &mut Cpu, _: &mut GuestMemory) {
    let mut state = state();
    let cell = match state.errno {
        Some(cell) => cell,
        None => {
            let cell = state.heap.alloc(4, 16).unwrap_or(0);
            state.errno = Some(cell);
            cell
        }
    };
    drop(state);
    ret(cpu, cell);
}

fn stack_chk_fail(cpu: &mut Cpu, _: &mut GuestMemory) {
    exec::stop(Stop::Fault {
        at: cpu.r[14] & !1,
        addr: cpu.r[13],
    })
}

fn exit(cpu: &mut Cpu, _: &mut GuestMemory) {
    exec::stop(Stop::Exit { code: cpu.r[0] })
}

fn abort(_: &mut Cpu, _: &mut GuestMemory) {
    exec::stop(Stop::Exit { code: 0xABAB_ABAB })
}

/// `int rand(void)`: the C standard's reference generator, as SceLibc's RAND_MAX is 0x7FFF.
fn rand(cpu: &mut Cpu, _: &mut GuestMemory) {
    let mut state = state();
    state.rand = state.rand.wrapping_mul(1_103_515_245).wrapping_add(12345);
    let value = (state.rand >> 16) & 0x7FFF;
    drop(state);
    ret(cpu, value);
}

fn srand(cpu: &mut Cpu, _: &mut GuestMemory) {
    state().rand = cpu.r[0];
}

// ---- time ----------------------------------------------------------------------------------

/// Microseconds since the guest process started.
fn process_micros() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_micros() as u64
}

fn ret64(cpu: &mut Cpu, value: u64) {
    cpu.r[0] = value as u32;
    cpu.r[1] = (value >> 32) as u32;
}

/// `SceUInt64 sceKernelGetProcessTimeWide(void)`.
fn get_process_time_wide(cpu: &mut Cpu, _: &mut GuestMemory) {
    ret64(cpu, process_micros());
}

/// `int sceKernelGetProcessTime(SceKernelSysClock *clock)`.
fn get_process_time(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let out = cpu.r[0];
    if out != 0 {
        let micros = process_micros();
        write(cpu, mem, out, &micros.to_le_bytes());
    }
    ret(cpu, 0);
}

/// `time_t time(time_t *t)`: seconds since the epoch, 32-bit on the Vita.
fn time(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as u32);
    let out = cpu.r[0];
    if out != 0 {
        write(cpu, mem, out, &now.to_le_bytes());
    }
    ret(cpu, now);
}

// ---- SceLibm ---------------------------------------------------------------------------------
//
// The Vita's libraries use the hard-float ABI: `float` arguments in s0, s1, `double` in d0, d1,
// integers and pointers in r0..., results in s0 / d0 / r0. (Checked on the game's own calls:
// `vmov.f32 s0, s16; blx floorf; vmov.f32 s16, s0`.) Host libm does the arithmetic; results can
// differ from Sony's library in the last bit for the transcendental functions.

fn f(cpu: &Cpu, i: u8) -> f32 {
    f32::from_bits(cpu.s(i))
}
fn d(cpu: &Cpu, i: usize) -> f64 {
    f64::from_bits(cpu.d[i])
}
fn ret_f(cpu: &mut Cpu, v: f32) {
    cpu.set_s(0, v.to_bits());
}
fn ret_d(cpu: &mut Cpu, v: f64) {
    cpu.d[0] = v.to_bits();
}

macro_rules! libm_f1 {
    ($name:ident, $op:expr) => {
        fn $name(cpu: &mut Cpu, _: &mut GuestMemory) {
            let op: fn(f32) -> f32 = $op;
            let r = op(f(cpu, 0));
            ret_f(cpu, r);
        }
    };
}
macro_rules! libm_f2 {
    ($name:ident, $op:expr) => {
        fn $name(cpu: &mut Cpu, _: &mut GuestMemory) {
            let op: fn(f32, f32) -> f32 = $op;
            let r = op(f(cpu, 0), f(cpu, 1));
            ret_f(cpu, r);
        }
    };
}
macro_rules! libm_d1 {
    ($name:ident, $op:expr) => {
        fn $name(cpu: &mut Cpu, _: &mut GuestMemory) {
            let op: fn(f64) -> f64 = $op;
            let r = op(d(cpu, 0));
            ret_d(cpu, r);
        }
    };
}
macro_rules! libm_d2 {
    ($name:ident, $op:expr) => {
        fn $name(cpu: &mut Cpu, _: &mut GuestMemory) {
            let op: fn(f64, f64) -> f64 = $op;
            let r = op(d(cpu, 0), d(cpu, 1));
            ret_d(cpu, r);
        }
    };
}

libm_f1!(truncf, f32::trunc);
libm_f1!(floorf, f32::floor);
libm_f1!(ceilf, f32::ceil);
libm_f1!(roundf, f32::round);
libm_f1!(sqrtf, f32::sqrt);
libm_f1!(acosf, f32::acos);
libm_f1!(asinf, f32::asin);
libm_f1!(atanf, f32::atan);
libm_f1!(tanf, f32::tan);
libm_f1!(expf, f32::exp);
libm_f2!(atan2f, f32::atan2);
libm_f2!(powf, f32::powf);
libm_f2!(fmodf, |x, y| x % y);
libm_f2!(nextafterf, next_after_f32);
libm_d1!(floor, f64::floor);
libm_d1!(ceil, f64::ceil);
libm_d1!(round, f64::round);
libm_d1!(rint, f64::round_ties_even);
libm_d1!(atan, f64::atan);
libm_d1!(acos, f64::acos);
libm_d1!(exp, f64::exp);
libm_d2!(pow, f64::powf);
libm_d2!(fmod, |x, y| x % y);
libm_d2!(nextafter, next_after_f64);

fn next_after_f32(x: f32, y: f32) -> f32 {
    if x.is_nan() || y.is_nan() {
        return x + y;
    }
    if x == y {
        return y;
    }
    if x == 0.0 {
        return f32::from_bits(1).copysign(y);
    }
    let bits = x.to_bits();
    let up = (y > x) == (x > 0.0);
    f32::from_bits(if up { bits + 1 } else { bits - 1 })
}

fn next_after_f64(x: f64, y: f64) -> f64 {
    if x.is_nan() || y.is_nan() {
        return x + y;
    }
    if x == y {
        return y;
    }
    if x == 0.0 {
        return f64::from_bits(1).copysign(y);
    }
    let bits = x.to_bits();
    let up = (y > x) == (x > 0.0);
    f64::from_bits(if up { bits + 1 } else { bits - 1 })
}

/// `ldexp(double x, int exp)` / `ldexpl` (long double is double on ARM).
fn ldexp(cpu: &mut Cpu, _: &mut GuestMemory) {
    let r = d(cpu, 0) * 2f64.powi(cpu.r[0] as i32);
    ret_d(cpu, r);
}

fn ldexpf(cpu: &mut Cpu, _: &mut GuestMemory) {
    let r = (f64::from(f(cpu, 0)) * 2f64.powi(cpu.r[0] as i32)) as f32;
    ret_f(cpu, r);
}

/// `double modf(double x, double *ip)`.
fn modf(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let x = d(cpu, 0);
    let whole = x.trunc();
    let out = cpu.r[0];
    write(cpu, mem, out, &whole.to_bits().to_le_bytes());
    ret_d(
        cpu,
        if x.is_infinite() {
            0.0f64.copysign(x)
        } else {
            x - whole
        },
    );
}

fn modff(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let x = f(cpu, 0);
    let whole = x.trunc();
    let out = cpu.r[0];
    write(cpu, mem, out, &whole.to_bits().to_le_bytes());
    ret_f(
        cpu,
        if x.is_infinite() {
            0.0f32.copysign(x)
        } else {
            x - whole
        },
    );
}

/// Dinkumware's classification codes, as `_Dtest` returns them.
fn classify(nan: bool, inf: bool, zero: bool, denormal: bool) -> u32 {
    let code: i16 = if nan {
        2 // _NANCODE
    } else if inf {
        1 // _INFCODE
    } else if zero {
        0
    } else if denormal {
        -2 // _DENORM
    } else {
        -1 // _FINITE
    };
    code as i32 as u32
}

/// `short _Dtest(double *px)`.
fn dtest(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let at = cpu.r[0];
    let x = f64::from_bits(mem.read_u64(at).unwrap_or_else(|| fault(cpu, at)));
    ret(
        cpu,
        classify(x.is_nan(), x.is_infinite(), x == 0.0, x.is_subnormal()),
    );
}

/// `short _FDtest(float *px)`.
fn fdtest(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let at = cpu.r[0];
    let x = f32::from_bits(mem.read_u32(at).unwrap_or_else(|| fault(cpu, at)));
    ret(
        cpu,
        classify(x.is_nan(), x.is_infinite(), x == 0.0, x.is_subnormal()),
    );
}

/// `short _Dsign(double x)` / `_FDsign(float x)`: nonzero when the sign bit is set.
fn dsign(cpu: &mut Cpu, _: &mut GuestMemory) {
    ret(cpu, u32::from(d(cpu, 0).is_sign_negative()) << 15);
}

fn fdsign(cpu: &mut Cpu, _: &mut GuestMemory) {
    ret(cpu, u32::from(f(cpu, 0).is_sign_negative()) << 15);
}

/// `double _Sinx(double x, unsigned int qoff, int quads)`: sin(x + qoff·π/2), so qoff = 0 is sin
/// and 1 is cos (Dinkumware's sin/cos core).
fn sinx(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (x, qoff) = (d(cpu, 0), cpu.r[0] & 3);
    let r = match qoff {
        0 => x.sin(),
        1 => x.cos(),
        2 => -x.sin(),
        _ => -x.cos(),
    };
    ret_d(cpu, r);
}

fn fsinx(cpu: &mut Cpu, _: &mut GuestMemory) {
    let (x, qoff) = (f(cpu, 0), cpu.r[0] & 3);
    let r = match qoff {
        0 => x.sin(),
        1 => x.cos(),
        2 => -x.sin(),
        _ => -x.cos(),
    };
    ret_f(cpu, r);
}

/// `double _Log(double x, int baseflag)`: 0 natural, 1 base 10, otherwise base 2.
fn log(cpu: &mut Cpu, _: &mut GuestMemory) {
    let x = d(cpu, 0);
    let r = match cpu.r[0] as i32 {
        0 => x.ln(),
        1 => x.log10(),
        _ => x.log2(),
    };
    ret_d(cpu, r);
}

fn flog(cpu: &mut Cpu, _: &mut GuestMemory) {
    let x = f(cpu, 0);
    let r = match cpu.r[0] as i32 {
        0 => x.ln(),
        1 => x.log10(),
        _ => x.log2(),
    };
    ret_f(cpu, r);
}

/// `ldiv_t ldiv(long numer, long denom)`: an 8-byte struct, returned through memory (AAPCS): r0
/// is the hidden result pointer, the arguments follow in r1, r2. Truncating division as in C.
fn ldiv(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (out, n, dn) = (cpu.r[0], cpu.r[1] as i32, cpu.r[2] as i32);
    if dn == 0 {
        exec::stop(Stop::Fault {
            at: cpu.r[14] & !1,
            addr: 0,
        });
    }
    let (q, r) = (n.wrapping_div(dn), n.wrapping_rem(dn));
    let mut bytes = q.to_le_bytes().to_vec();
    bytes.extend_from_slice(&r.to_le_bytes());
    write(cpu, mem, out, &bytes);
}

fn labs(cpu: &mut Cpu, _: &mut GuestMemory) {
    ret(cpu, (cpu.r[0] as i32).wrapping_abs() as u32);
}

// ---- SceSysmem: memory blocks -------------------------------------------------------------

const SCE_KERNEL_ERROR_INVALID_ARGUMENT: u32 = 0x8002_0005;
const SCE_KERNEL_ERROR_ILLEGAL_ADDR: u32 = 0x8002_0006;
const SCE_KERNEL_ERROR_INVALID_UID: u32 = 0x8002_4501;
const SCE_KERNEL_ERROR_ILLEGAL_MEMBLOCK_SIZE: u32 = 0x8002_4B05;
const SCE_KERNEL_ERROR_NO_FREE_PHYSICAL_PAGE_CDRAM: u32 = 0x8002_4309;
const SCE_KERNEL_ERROR_NO_MEMORY: u32 = 0x8002_710B;
const PHYMEMPART_MASK: u32 = 0x00F0_0000;
const PHYMEMPART_CDRAM: u32 = 0x0040_0000;
const PHYMEMPART_PHYCONT: u32 = 0x0080_0000;

/// `SceUID sceKernelAllocMemBlock(const char *name, SceKernelMemBlockType type, SceSize size,
/// SceKernelAllocMemBlockOpt *opt)`. Size and alignment rules as Vita3K's SceSysmem: the size is
/// a multiple of 4 KiB (256 KiB for CDRAM, 1 MiB for physically contiguous memory), and an
/// alignment comes from the options when `attr` has bit 2 (HAS_ALIGNMENT).
fn alloc_mem_block(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (name_ptr, kind, size, opt) = (cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]);
    if name_ptr == 0 {
        return ret(cpu, SCE_KERNEL_ERROR_ILLEGAL_ADDR);
    }
    let name = String::from_utf8_lossy(&cstr(cpu, mem, name_ptr, 32)).into_owned();
    let (minimum, size_error) = match kind & PHYMEMPART_MASK {
        PHYMEMPART_CDRAM => (0x4_0000, SCE_KERNEL_ERROR_NO_FREE_PHYSICAL_PAGE_CDRAM),
        PHYMEMPART_PHYCONT => (0x10_0000, SCE_KERNEL_ERROR_INVALID_ARGUMENT),
        _ => (0x1000, SCE_KERNEL_ERROR_ILLEGAL_MEMBLOCK_SIZE),
    };
    if size == 0 {
        return ret(cpu, SCE_KERNEL_ERROR_INVALID_ARGUMENT);
    }
    if size % minimum != 0 {
        return ret(cpu, size_error);
    }
    let mut align = minimum;
    if opt != 0 {
        let attr = mem.read_u32(opt + 4).unwrap_or_else(|| fault(cpu, opt + 4));
        if attr & 4 != 0 {
            let requested = mem.read_u32(opt + 8).unwrap_or_else(|| fault(cpu, opt + 8));
            if requested != 0 && !requested.is_power_of_two() {
                return ret(cpu, SCE_KERNEL_ERROR_INVALID_ARGUMENT);
            }
            align = align.max(requested);
        }
    }
    let mut state = state();
    let Some(base) = state.memblock_space.alloc(size, align) else {
        drop(state);
        return ret(cpu, SCE_KERNEL_ERROR_NO_MEMORY);
    };
    let uid = state.next_uid;
    state.next_uid += 2;
    state.memblocks.insert(uid, (base, size, name));
    drop(state);
    // Fresh blocks read as zero; reuse of a freed range must too.
    write(cpu, mem, base, &vec![0; size as usize]);
    ret(cpu, uid);
}

/// Address space for a guest thread's stack, from the memory-block range.
pub fn alloc_memblock_space(size: u32) -> Option<u32> {
    state().memblock_space.alloc(size, 0x1000)
}

/// `int sceKernelGetMemBlockBase(SceUID uid, void **base)`.
fn get_mem_block_base(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (uid, out) = (cpu.r[0], cpu.r[1]);
    let base = state().memblocks.get(&uid).map(|b| b.0);
    match base {
        Some(base) => {
            write(cpu, mem, out, &base.to_le_bytes());
            ret(cpu, 0);
        }
        None => ret(cpu, SCE_KERNEL_ERROR_INVALID_UID),
    }
}

/// `int sceKernelFreeMemBlock(SceUID uid)`.
fn free_mem_block(cpu: &mut Cpu, _: &mut GuestMemory) {
    let uid = cpu.r[0];
    let mut state = state();
    let result = match state.memblocks.remove(&uid) {
        Some((base, _, _)) => {
            state.memblock_space.free(base);
            0
        }
        None => SCE_KERNEL_ERROR_INVALID_UID,
    };
    drop(state);
    ret(cpu, result);
}

/// Every implemented import: name and handler.
pub const TABLE: &[(&str, Hle)] = &[
    ("sceKernelLoadStartModule", modules::load_start_module),
    ("sceClibMemcpy_safe", memmove_safe),
    // Integer division by zero: the run-time's handlers return 0 as the quotient.
    ("__sce_aeabi_idiv0", zero),
    ("__sce_aeabi_ldiv0", zero),
    ("scePhotoExportFromData", jpeg::photo_export_from_data),
    ("sceJpegInitMJpeg", jpeg::accept),
    ("sceJpegInitMJpegWithParam", jpeg::accept),
    ("sceJpegFinishMJpeg", jpeg::accept),
    ("sceJpegGetOutputInfo", jpeg::get_output_info),
    ("sceJpegDecodeMJpeg", jpeg::decode_rgba),
    ("sceJpegDecodeMJpegYCbCr", jpeg::decode_ycbcr),
    ("sceJpegCsc", jpeg::csc_basic),
    ("sceJpegMJpegCsc", jpeg::csc_mjpeg),
    ("sceJpegEncoderGetContextSize", jpeg::enc_context_size),
    ("sceJpegEncoderInit", jpeg::enc_init),
    ("sceJpegEncoderInitWithParam", jpeg::enc_init_with_param),
    (
        "sceJpegEncoderSetCompressionRatio",
        jpeg::enc_set_compression_ratio,
    ),
    ("sceJpegEncoderSetHeaderMode", jpeg::enc_set_header_mode),
    ("sceJpegEncoderCsc", jpeg::enc_csc),
    ("sceJpegEncoderEncode", jpeg::enc_encode),
    ("sceJpegEncoderEnd", jpeg::accept),
    ("sceVideodecInitLibrary", zero),
    ("sceVideodecTermLibrary", zero),
    (
        "sceAvcdecQueryDecoderMemSize",
        video::query_decoder_mem_size,
    ),
    ("sceAvcdecCreateDecoder", video::create_decoder),
    ("sceAvcdecDecode", video::decode),
    ("sceAvcdecDecodeStop", video::decode_stop),
    ("sceAvcdecDecodeAvailableSize", video::decode_available_size),
    ("sceAvcdecDecodeFlush", video::decode_flush),
    ("sceAvcdecDeleteDecoder", video::delete_decoder),
    // heap
    ("malloc", malloc),
    ("free", free),
    ("calloc", calloc),
    ("realloc", realloc),
    ("memalign", memalign),
    // memory and strings
    ("memcpy", memcpy),
    ("sceClibMemcpy", memcpy),
    ("memmove", memcpy),
    ("sceClibMemmove", memcpy),
    ("memset", memset),
    ("sceClibMemset", memset),
    ("memcmp", memcmp),
    ("memchr", memchr),
    ("strlen", strlen),
    ("strcpy", strcpy),
    ("strncpy", strncpy),
    ("strcat", strcat),
    ("strncat", strncat),
    ("strcmp", strcmp),
    ("strncmp", strncmp),
    ("strchr", strchr),
    ("strrchr", strrchr),
    ("strstr", strstr),
    // C and C++ runtime
    ("__cxa_guard_acquire", cxa_guard_acquire),
    ("__cxa_guard_release", cxa_guard_release),
    ("__aeabi_atexit", aeabi_atexit),
    ("__cxa_atexit", cxa_atexit),
    ("__cxa_set_dso_handle_main", nothing),
    ("sceLibcSetHeapInitError", nothing),
    ("_sceLibcErrnoLoc", errno_loc),
    ("__stack_chk_fail", stack_chk_fail),
    ("exit", exit),
    ("abort", abort),
    ("rand", rand),
    ("srand", srand),
    ("__at_quick_exit", zero),
    ("ldiv", ldiv),
    // System modules are this layer's own code: loading one always succeeds.
    ("sceSysmoduleLoadModule", zero),
    ("sceSysmoduleUnloadModule", zero),
    // System UI and crash reporting: settings with no effect off the console.
    ("sceScreenShotDisable", zero),
    ("sceScreenShotEnable", zero),
    ("sceScreenShotSetOverlayImage", zero),
    ("sceShutterSoundPlay", zero),
    ("sceCoredumpRegisterCoredumpHandler", zero),
    ("sceCoredumpUnregisterCoredumpHandler", zero),
    ("sceCoredumpWriteUserData", zero),
    ("scePowerSetConfigurationMode", zero),
    ("sceAppMgrAcquireBgmPort", zero),
    ("sceAppMgrReleaseBgmPort", zero),
    ("labs", labs),
    // The module's TLS template is registered with libc; nothing reads it until __tls_get_addr.
    ("_sceLdTlsRegisterModuleInfo", zero),
    // C++ iostream static initialisation objects: the game does no stream I/O through them.
    ("_ZNSt8ios_base4InitC1Ev", nothing),
    ("_ZNSt8ios_base4InitD1Ev", nothing),
    ("_ZNSt6_WinitC1Ev", nothing),
    ("_ZNSt6_WinitD1Ev", nothing),
    // time
    ("sceKernelGetProcessTimeWide", get_process_time_wide),
    ("sceKernelGetProcessTime", get_process_time),
    ("time", time),
    ("sceKernelPowerTick", zero),
    // SceSysmem
    ("sceKernelAllocMemBlock", alloc_mem_block),
    ("sceKernelGetMemBlockBase", get_mem_block_base),
    ("sceKernelFreeMemBlock", free_mem_block),
    // SceGxm
    ("sceGxmInitialize", gxm::initialize),
    ("sceGxmTerminate", gxm::terminate),
    ("sceGxmCreateContext", gxm::create_context),
    ("sceGxmDestroyContext", gxm::destroy_context),
    ("sceGxmMapMemory", gxm::map_memory),
    ("sceGxmUnmapMemory", gxm::unmap_memory),
    ("sceGxmMapVertexUsseMemory", gxm::map_vertex_usse),
    ("sceGxmMapFragmentUsseMemory", gxm::map_fragment_usse),
    ("sceGxmUnmapVertexUsseMemory", gxm::unmap_vertex_usse),
    ("sceGxmUnmapFragmentUsseMemory", gxm::unmap_fragment_usse),
    (
        "sceGxmGetRenderTargetMemSize",
        gxm::get_render_target_mem_size,
    ),
    // The camera is never in use: inactive, settings accepted.
    ("sceCameraIsActive", zero),
    ("sceCameraOpen", zero),
    ("sceCameraClose", zero),
    ("sceCameraStart", zero),
    ("sceCameraStop", zero),
    ("sceCameraRead", zero),
    ("sceCameraSetReverse", zero),
    ("sceCameraSetAutoControlHold", zero),
    ("sceCameraSetISO", zero),
    ("sceCameraSetNightmode", zero),
    ("sceCameraSetWhiteBalance", zero),
    ("sceCameraSetAntiFlicker", zero),
    ("sceAudiodecInitLibrary", zero),
    ("sceAudiodecTermLibrary", zero),
    ("sceAudiodecCreateDecoder", audio::create_decoder),
    ("sceAudiodecDecode", audio::decode),
    ("sceAudiodecDeleteDecoder", audio::delete_decoder),
    ("sceNgsSystemGetRequiredMemorySize", ngs::system_memory_size),
    ("sceNgsSystemInit", ngs::system_init),
    ("sceNgsSystemUpdate", ngs::system_update),
    ("sceNgsSystemRelease", ngs::system_release),
    ("sceNgsRackGetRequiredMemorySize", ngs::rack_memory_size),
    ("sceNgsRackInit", ngs::rack_init),
    ("sceNgsRackGetVoiceHandle", ngs::rack_get_voice),
    ("sceNgsRackRelease", ngs::rack_release),
    ("sceNgsVoiceDefGetTemplate1", ngs::def_template1),
    ("sceNgsVoiceDefGetMasterBuss", ngs::def_master),
    ("sceNgsVoiceLockParams", ngs::lock_params),
    ("sceNgsVoiceUnlockParams", ngs::unlock_params),
    ("sceNgsVoiceGetStateData", ngs::get_state_data),
    ("sceNgsVoiceGetInfo", ngs::voice_get_info),
    ("sceNgsVoicePlay", ngs::voice_play),
    ("sceNgsVoiceKill", ngs::voice_kill),
    ("sceNgsVoiceSetModuleCallback", ngs::set_module_callback),
    ("sceNgsVoicePatchSetVolumesMatrix", ngs::set_volumes_matrix),
    ("sceNgsPatchCreateRouting", ngs::create_routing),
    ("sceNgsPatchRemoveRouting", ngs::remove_routing),
    ("sceNgsPatchGetInfo", ngs::patch_get_info),
    ("sceNpAuthInit", zero),
    ("sceNpAuthTerm", zero),
    ("sceNpBasicInit", zero),
    ("sceNpBasicTerm", zero),
    ("sceNpActivityInit", zero),
    ("sceNpActivityTerm", zero),
    ("sceSslInit", zero),
    ("sceSslTerm", zero),
    ("sceHttpInit", zero),
    ("sceHttpTerm", zero),
    ("sceKernelGetProcessParam", modules::get_process_param),
    (
        "sceKernelGetModuleInfoByAddr",
        modules::get_module_info_by_addr,
    ),
    ("sceKernelLibcTime", modules::libc_time),
    ("sceKernelLibcGettimeofday", modules::libc_gettimeofday),
    ("sceKernelLibcClock", modules::libc_clock),
    ("sceKernelLibcGmtime_r", modules::libc_gmtime_r),
    ("sceKernelLibcLocaltime_r", modules::libc_gmtime_r),
    ("sceKernelLibcMktime", modules::libc_mktime),
    ("sceKernelGetStdin", modules::get_stdin),
    ("sceKernelGetStdout", modules::get_stdout),
    ("sceKernelGetStderr", modules::get_stderr),
    ("sceKernelExitProcess", modules::exit_process),
    ("sceKernelCallAbortHandler", modules::call_abort_handler),
    ("sceKernelCallModuleExit", zero),
    ("sceClibPrintf", modules::clib_printf),
    ("sceClibSnprintf", modules::clib_snprintf),
    (
        "sceKernelRegisterThreadEventHandler",
        modules::register_thread_event_handler,
    ),
    ("sceKernelUnregisterThreadEventHandler", zero),
    ("sceKernelFindMemBlockByAddr", find_mem_block_by_addr),
    ("__tls_get_addr", tls_get_addr),
    ("sceCtrlSetSamplingMode", dev::ctrl_set_sampling_mode),
    ("sceCtrlPeekBufferPositive", dev::ctrl_peek),
    ("sceCtrlReadBufferPositive", dev::ctrl_peek),
    ("sceTouchGetPanelInfo", dev::touch_get_panel_info),
    ("sceTouchRead", dev::touch_peek),
    ("sceTouchPeek", dev::touch_peek),
    ("sceTouchSetSamplingState", zero),
    ("sceTouchEnableTouchForce", zero),
    // The console at rest: the game's buffers stay as it left them.
    ("sceMotionReset", zero),
    ("sceMotionStartSampling", zero),
    ("sceMotionStopSampling", zero),
    ("sceMotionGetState", zero),
    ("sceMotionGetSensorState", zero),
    ("sceDisplayGetRefreshRate", dev::display_get_refresh_rate),
    (
        "sceDisplayWaitVblankStartMulti",
        dev::display_wait_vblank_multi,
    ),
    ("sceDisplaySetFrameBuf", dev::display_set_frame_buf),
    ("sceAudioOutOpenPort", dev::audio_open_port),
    ("sceAudioOutOutput", dev::audio_output),
    ("sceAudioOutSetVolume", dev::audio_set_volume),
    ("sceAudioOutReleasePort", dev::audio_release_port),
    ("sceCommonDialogUpdate", zero),
    ("sceMsgDialogInit", dev::msg_init),
    ("sceMsgDialogGetStatus", dev::msg_status),
    ("sceMsgDialogGetResult", dev::msg_result),
    ("sceMsgDialogTerm", dev::msg_term),
    ("sceSaveDataDialogInit", crate::savedialog::init),
    ("sceSaveDataDialogGetStatus", crate::savedialog::status),
    (
        "sceSaveDataDialogGetSubStatus",
        crate::savedialog::sub_status,
    ),
    ("sceSaveDataDialogGetResult", crate::savedialog::result),
    ("sceSaveDataDialogContinue", crate::savedialog::continue_),
    ("sceSaveDataDialogSubClose", crate::savedialog::sub_close),
    ("sceSaveDataDialogFinish", crate::savedialog::finish),
    ("sceSaveDataDialogTerm", crate::savedialog::term),
    (
        "sceSaveDataDialogProgressBarInc",
        crate::savedialog::progress_inc,
    ),
    (
        "sceSaveDataDialogProgressBarSetValue",
        crate::savedialog::progress_set,
    ),
    ("sceImeDialogInit", dev::ime_init),
    ("sceImeDialogGetStatus", dev::ime_status),
    ("sceImeDialogGetResult", dev::ime_result),
    ("sceImeDialogTerm", dev::ime_term),
    ("sceImeDialogAbort", zero),
    ("sceNetCheckDialogInit", dev::net_check_init),
    ("sceNetCheckDialogGetStatus", dev::net_check_status),
    ("sceNetCheckDialogGetResult", dev::net_check_result),
    ("sceNetCheckDialogTerm", dev::net_check_term),
    ("scePhotoImportDialogInit", dev::photo_init),
    ("scePhotoImportDialogGetStatus", dev::photo_status),
    ("scePhotoImportDialogGetResult", dev::photo_result),
    ("scePhotoImportDialogTerm", dev::photo_term),
    ("sceNpTrophySetupDialogInit", dev::trophy_setup_init),
    ("sceNpTrophySetupDialogGetStatus", dev::trophy_setup_status),
    ("sceNpTrophySetupDialogGetResult", dev::trophy_setup_result),
    ("sceNpTrophySetupDialogTerm", dev::trophy_setup_term),
    ("sceNetInit", dev::net_init),
    ("sceNetTerm", zero),
    ("sceNetCtlInit", zero),
    ("sceNetCtlTerm", zero),
    ("sceNetCtlCheckCallback", zero),
    ("sceNetCtlInetGetState", dev::net_ctl_inet_get_state),
    ("sceNpInit", zero),
    ("sceNpTerm", zero),
    ("sceNpGetServiceState", dev::np_get_service_state),
    ("sceNpManagerGetNpId", dev::np_get_np_id),
    (
        "sceNpManagerGetChatRestrictionFlag",
        dev::np_chat_restriction,
    ),
    ("sceNpManagerGetContentRatingFlag", dev::np_content_rating),
    ("sceNpTrophyInit", zero),
    ("sceNpTrophyTerm", zero),
    ("sceNpTrophyCreateContext", dev::trophy_create),
    ("sceNpTrophyCreateHandle", dev::trophy_create),
    ("sceNpTrophyDestroyContext", zero),
    ("sceNpTrophyDestroyHandle", zero),
    ("sceNpTrophyUnlockTrophy", dev::trophy_unlock),
    ("sceNpTrophyGetTrophyUnlockState", dev::trophy_unlock_state),
    (
        "sceAppMgrReceiveSystemEvent",
        dev::appmgr_receive_system_event,
    ),
    ("_sceAppMgrGetAppState", dev::appmgr_get_app_state),
    ("sceAppUtilInit", apputil::init),
    ("sceAppUtilShutdown", apputil::accept),
    ("sceAppUtilSaveDataMount", apputil::accept),
    ("sceAppUtilSaveDataUmount", apputil::accept),
    ("sceAppUtilMusicMount", apputil::accept),
    ("sceAppUtilMusicUmount", apputil::accept),
    ("sceAppUtilPhotoMount", apputil::accept),
    ("sceAppUtilPhotoUmount", apputil::accept),
    ("sceAppUtilSaveDataSlotGetParam", apputil::slot_get_param),
    ("sceAppUtilSaveDataSlotSetParam", apputil::slot_set_param),
    ("sceAppUtilSaveDataDataSave", apputil::data_save),
    ("sceAppUtilSaveDataDataRemove", apputil::data_remove),
    ("sceAppUtilDrmOpen", apputil::drm_open),
    ("sceAppUtilDrmClose", apputil::drm_close),
    ("sceKernelGetProcessId", kernel::get_process_id),
    ("sceKernelGetThreadInfo", kernel::get_thread_info),
    (
        "sceKernelGetThreadCurrentPriority",
        kernel::get_thread_current_priority,
    ),
    ("sceKernelGetTLSAddr", kernel::get_tls_addr),
    ("sceKernelExitThread", kernel::exit_thread),
    ("sceKernelGetSystemTimeWide", kernel::get_system_time_wide),
    // Scheduling hints: every guest thread is a host thread the host schedules.
    ("sceKernelChangeThreadPriority2", zero),
    ("sceKernelChangeThreadPriority", zero),
    ("sceKernelChangeThreadCpuAffinityMask", zero),
    ("sceKernelGetThreadCpuAffinityMask2", zero),
    ("sceKernelChangeThreadVfpException", zero),
    ("sceAppMgrIsGameProgram", zero),
    ("sceDbgAssertionHandler", dbg_assertion),
    ("sceFiosOverlayResolveWithRangeSync02", fios_overlay_resolve),
    ("sceFiosOverlayGetList02", fios_overlay_none),
    ("sceFiosOverlayAddForProcess02", zero),
    ("sceFiosOverlayRemoveForProcess02", zero),
    ("sceFiosOverlayModifyForProcess02", zero),
    ("sceFiosOverlayGetInfoForProcess02", zero),
    ("sceFiosOverlayThreadSetDisabled02", zero),
    ("sceFiosOverlayGetRecommendedScheduler02", zero),
    ("sceRtcGetCurrentTick", rtc::get_current_tick),
    ("sceRtcGetCurrentNetworkTick", rtc::get_current_tick),
    ("sceRtcGetCurrentClock", rtc::get_current_clock),
    ("sceRtcGetTickResolution", rtc::get_tick_resolution),
    ("sceRtcGetTick", rtc::get_tick),
    ("sceRtcSetTick", rtc::set_tick),
    ("sceRtcSetTime64_t", rtc::set_time64),
    ("sceRtcGetTime64_t", rtc::get_time64),
    ("sceRtcConvertUtcToLocalTime", rtc::convert_zone),
    ("sceRtcConvertLocalTimeToUtc", rtc::convert_zone),
    ("sceIoOpen", io::open),
    ("sceIoClose", io::close),
    ("sceIoRead", io::read_fd),
    ("sceIoWrite", io::write_fd),
    ("sceIoPread", io::pread),
    ("sceIoPwrite", io::pwrite),
    ("sceIoLseek", io::lseek),
    ("sceIoGetstat", io::getstat),
    ("sceIoGetstatByFd", io::getstat_by_fd),
    ("sceIoChstat", io::accept),
    ("sceIoSync", io::accept),
    ("sceIoSyncByFd", io::accept),
    ("sceIoIoctl", io::accept),
    ("sceIoDevctl", io::devctl),
    ("sceIoDopen", io::dopen),
    ("sceIoDread", io::dread),
    ("sceIoDclose", io::dclose),
    ("sceIoMkdir", io::mkdir),
    ("sceIoRmdir", io::rmdir),
    ("sceIoRemove", io::remove),
    ("sceIoRename", io::rename),
    ("sceUltUlthreadRuntimeGetWorkAreaSize", ult::work_area_size),
    ("_sceUltUlthreadRuntimeOptParamInitialize", ult::accept),
    ("_sceUltUlthreadRuntimeCreate", ult::accept),
    ("sceUltUlthreadRuntimeDestroy", ult::accept),
    (
        "sceUltWaitingQueueResourcePoolGetWorkAreaSize",
        ult::work_area_size,
    ),
    (
        "_sceUltWaitingQueueResourcePoolOptParamInitialize",
        ult::accept,
    ),
    ("_sceUltWaitingQueueResourcePoolCreate", ult::accept),
    ("sceUltWaitingQueueResourcePoolDestroy", ult::accept),
    (
        "sceUltQueueDataResourcePoolGetWorkAreaSize",
        ult::queue_data_pool_work_area_size,
    ),
    (
        "_sceUltQueueDataResourcePoolOptParamInitialize",
        ult::accept,
    ),
    (
        "_sceUltQueueDataResourcePoolCreate",
        ult::queue_data_pool_create,
    ),
    (
        "sceUltQueueDataResourcePoolDestroy",
        ult::queue_data_pool_destroy,
    ),
    ("_sceUltUlthreadOptParamInitialize", ult::accept),
    ("_sceUltUlthreadCreate", ult::ulthread_create),
    ("sceUltUlthreadJoin", ult::ulthread_join),
    ("sceUltUlthreadExit", ult::ulthread_exit),
    ("sceUltUlthreadYield", ult::ulthread_yield),
    ("_sceUltMutexOptParamInitialize", ult::accept),
    ("_sceUltMutexCreate", ult::mutex_create),
    ("sceUltMutexDestroy", ult::mutex_destroy),
    ("sceUltMutexLock", ult::mutex_lock),
    ("sceUltMutexTryLock", ult::mutex_try_lock),
    ("sceUltMutexUnlock", ult::mutex_unlock),
    ("_sceUltConditionVariableOptParamInitialize", ult::accept),
    ("_sceUltConditionVariableCreate", ult::cond_create),
    ("sceUltConditionVariableDestroy", ult::cond_destroy),
    ("sceUltConditionVariableWait", ult::cond_wait),
    ("sceUltConditionVariableSignal", ult::cond_signal),
    ("sceUltConditionVariableSignalAll", ult::cond_signal_all),
    ("_sceUltQueueOptParamInitialize", ult::accept),
    ("_sceUltQueueCreate", ult::queue_create),
    ("sceUltQueueDestroy", ult::queue_destroy),
    ("sceUltQueuePush", ult::queue_push),
    ("sceUltQueueTryPush", ult::queue_try_push),
    ("sceUltQueuePop", ult::queue_pop),
    ("sceUltQueueTryPop", ult::queue_try_pop),
    ("sceGxmCreateRenderTarget", gxm::create_render_target),
    ("sceGxmDestroyRenderTarget", gxm::destroy_render_target),
    (
        "sceGxmRenderTargetGetDriverMemBlock",
        gxm::render_target_get_driver_mem_block,
    ),
    ("sceGxmColorSurfaceInit", gxm::color_surface_init),
    (
        "sceGxmDepthStencilSurfaceInit",
        gxm::depth_stencil_surface_init,
    ),
    ("sceGxmDepthStencilSurfaceSetForceStoreMode", zero),
    ("sceGxmSyncObjectCreate", gxm::sync_object_create),
    ("sceGxmSyncObjectDestroy", gxm::sync_object_destroy),
    (
        "sceGxmProgramGetParameterCount",
        gxm::program_get_parameter_count,
    ),
    ("sceGxmProgramGetParameter", gxm::program_get_parameter),
    (
        "sceGxmProgramFindParameterByName",
        gxm::program_find_parameter_by_name,
    ),
    (
        "sceGxmProgramParameterGetCategory",
        gxm::parameter_get_category,
    ),
    ("sceGxmProgramParameterGetType", gxm::parameter_get_type),
    (
        "sceGxmProgramParameterGetComponentCount",
        gxm::parameter_get_component_count,
    ),
    (
        "sceGxmProgramParameterGetArraySize",
        gxm::parameter_get_array_size,
    ),
    (
        "sceGxmProgramParameterGetResourceIndex",
        gxm::parameter_get_resource_index,
    ),
    ("sceGxmShaderPatcherCreate", gxm::shader_patcher_create),
    ("sceGxmShaderPatcherDestroy", gxm::shader_patcher_destroy),
    (
        "sceGxmShaderPatcherRegisterProgram",
        gxm::shader_patcher_register_program,
    ),
    (
        "sceGxmShaderPatcherUnregisterProgram",
        gxm::shader_patcher_unregister_program,
    ),
    (
        "sceGxmShaderPatcherGetProgramFromId",
        gxm::shader_patcher_get_program_from_id,
    ),
    (
        "sceGxmShaderPatcherCreateVertexProgram",
        gxm::shader_patcher_create_vertex_program,
    ),
    (
        "sceGxmShaderPatcherCreateFragmentProgram",
        gxm::shader_patcher_create_fragment_program,
    ),
    (
        "sceGxmShaderPatcherAddRefFragmentProgram",
        gxm::shader_patcher_add_ref_program,
    ),
    (
        "sceGxmShaderPatcherReleaseVertexProgram",
        gxm::shader_patcher_release_program,
    ),
    (
        "sceGxmShaderPatcherReleaseFragmentProgram",
        gxm::shader_patcher_release_program,
    ),
    ("sceGxmSetVertexProgram", gxm::set_vertex_program),
    ("sceGxmSetFragmentProgram", gxm::set_fragment_program),
    (
        "sceGxmReserveVertexDefaultUniformBuffer",
        gxm::reserve_vertex_default_uniform_buffer,
    ),
    (
        "sceGxmReserveFragmentDefaultUniformBuffer",
        gxm::reserve_fragment_default_uniform_buffer,
    ),
    ("sceGxmSetUniformDataF", gxm::set_uniform_data_f),
    ("sceGxmBeginScene", gxm::begin_scene),
    ("sceGxmEndScene", gxm::end_scene),
    ("sceGxmDraw", gxm::draw),
    ("sceGxmFinish", zero),
    ("sceGxmTransferFinish", zero),
    ("sceGxmTransferCopy", gxm::transfer_copy),
    ("sceGxmPadHeartbeat", zero),
    ("sceGxmDisplayQueueAddEntry", gxm::display_queue_add_entry),
    ("sceGxmDisplayQueueFinish", gxm::display_queue_finish),
    // Render state with no effect until scenes are rendered (M5/M6).
    ("sceGxmSetVertexStream", gxm::set_vertex_stream),
    ("sceGxmSetFragmentTexture", gxm::set_fragment_texture),
    ("sceGxmSetViewport", gxm::set_viewport),
    ("sceGxmSetCullMode", gxm::set_cull_mode),
    ("sceGxmSetTwoSidedEnable", gxm::set_two_sided_enable),
    ("sceGxmSetFrontDepthFunc", gxm::set_front_depth_func),
    (
        "sceGxmSetFrontDepthWriteEnable",
        gxm::set_front_depth_write_enable,
    ),
    ("sceGxmSetBackDepthWriteEnable", gxm::set_state),
    ("sceGxmSetFrontPolygonMode", gxm::set_front_polygon_mode),
    ("sceGxmSetRegionClip", gxm::set_region_clip),
    ("sceGxmSetVisibilityBuffer", gxm::set_state),
    ("sceGxmSetFrontVisibilityTestEnable", gxm::set_state),
    ("sceGxmSetFrontVisibilityTestIndex", gxm::set_state),
    ("sceGxmSetFrontVisibilityTestOp", gxm::set_state),
    ("sceGxmTextureInitLinear", gxm::texture_init_linear),
    (
        "sceGxmTextureInitLinearStrided",
        gxm::texture_init_linear_strided,
    ),
    ("sceGxmTextureInitSwizzled", gxm::texture_init_swizzled),
    ("sceGxmTextureInitTiled", gxm::texture_init_tiled),
    ("sceGxmTextureInitCube", gxm::texture_init_cube),
    ("sceGxmTextureSetMinFilter", gxm::texture_set_min_filter),
    ("sceGxmTextureSetMagFilter", gxm::texture_set_mag_filter),
    ("sceGxmTextureSetMipFilter", gxm::texture_set_mip_filter),
    ("sceGxmTextureSetUAddrMode", gxm::texture_set_u_addr_mode),
    ("sceGxmTextureSetVAddrMode", gxm::texture_set_v_addr_mode),
    ("sceGxmTextureSetLodBias", gxm::set_state),
    // SceThreadmgr and SceLibKernel synchronisation
    ("sceKernelCreateLwMutex", kernel::create_lw_mutex),
    ("sceKernelDeleteLwMutex", kernel::delete_lw_mutex),
    ("sceKernelLockLwMutex", kernel::lock_lw_mutex),
    ("sceKernelTryLockLwMutex", kernel::try_lock_lw_mutex),
    ("sceKernelUnlockLwMutex", kernel::unlock_lw_mutex),
    ("sceKernelCreateLwCond", kernel::create_lw_cond),
    ("sceKernelDeleteLwCond", kernel::delete_lw_cond),
    ("sceKernelWaitLwCond", kernel::wait_lw_cond),
    ("sceKernelSignalLwCond", kernel::signal_lw_cond),
    ("sceKernelSignalLwCondAll", kernel::signal_lw_cond_all),
    ("sceKernelCreateSema", kernel::create_sema),
    ("sceKernelDeleteSema", kernel::delete_sema),
    ("sceKernelWaitSema", kernel::wait_sema),
    ("sceKernelSignalSema", kernel::signal_sema),
    ("sceKernelCreateThread", kernel::create_thread),
    ("sceKernelStartThread", kernel::start_thread),
    ("sceKernelGetThreadId", kernel::get_thread_id),
    ("sceKernelDelayThread", kernel::delay_thread),
    ("sceKernelWaitThreadEnd", kernel::wait_thread_end),
    ("sceKernelDeleteThread", kernel::delete_thread),
    ("sceKernelExitDeleteThread", kernel::exit_delete_thread),
    // SceLibm
    ("truncf", truncf),
    ("floorf", floorf),
    ("ceilf", ceilf),
    ("roundf", roundf),
    ("sqrtf", sqrtf),
    ("acosf", acosf),
    ("asinf", asinf),
    ("atanf", atanf),
    ("tanf", tanf),
    ("expf", expf),
    ("atan2f", atan2f),
    ("powf", powf),
    ("fmodf", fmodf),
    ("nextafterf", nextafterf),
    ("floor", floor),
    ("ceil", ceil),
    ("round", round),
    ("rint", rint),
    ("atan", atan),
    ("acos", acos),
    ("exp", exp),
    ("pow", pow),
    ("fmod", fmod),
    ("nextafter", nextafter),
    ("ldexp", ldexp),
    ("ldexpl", ldexp),
    ("ldexpf", ldexpf),
    ("modf", modf),
    ("modff", modff),
    ("_Dtest", dtest),
    ("_FDtest", fdtest),
    ("_Dsign", dsign),
    ("_FDsign", fdsign),
    ("_Sinx", sinx),
    ("_FSinx", fsinx),
    ("_Log", log),
    ("_FLog", flog),
];

/// Register the handlers for the imports this module has: `imports` is (stub, NID, name).
pub fn register(mut program: Program, imports: &[(u32, u32, String)]) -> Program {
    for (_, nid, name) in imports {
        if let Some((_, handler)) = TABLE.iter().find(|(n, _)| n == name) {
            program = program.hle(*nid, *handler);
        }
    }
    program
}

/// The names with a handler.
pub fn implemented() -> std::collections::HashSet<&'static str> {
    TABLE.iter().map(|(name, _)| *name).collect()
}
