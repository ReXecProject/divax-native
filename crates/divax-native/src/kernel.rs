//! The hottest system calls of the engine and its libraries, answered where they are asked: TLS
//! lookup, the engine's timer class, its sleep, its refresh-rate query, and libfios2's thread id.
//!
//! Before this, each went through an import stub to the system layer: about 10 million calls in a
//! 140 s run, 8.9 million of them `sceKernelGetTLSAddr` from one libc function.

use std::sync::OnceLock;
use std::time::Duration;

use divax_rt::system::{process_micros, thread_id};
use divax_rt::{Cpu, GuestMemory};

use crate::guest::{call, r32, w32};

/// What only the platform knows.
pub struct Platform {
    /// The display's refresh rate as the game is told it (it follows the frame-rate setting).
    pub refresh_rate: fn() -> f32,
    /// The frame rate the guest is actually ticking at now (Hz): the target rate for fixed
    /// settings, the measured cadence for unlimited.
    pub frame_rate: fn() -> f32,
    /// Controller samples (`SceCtrlData`, 32 bytes) to `data`: `(port, data, count)` → count.
    pub ctrl_read: fn(&mut GuestMemory, u32, u32, u32) -> u32,
    /// Touch samples (`SceTouchData`, 0x90 bytes) to `data`: `(port, data, count)` → count.
    pub touch_read: fn(&mut GuestMemory, u32, u32, u32) -> u32,
    /// Wait for the `count`th vertical blank, at the rate of the frame-rate setting.
    pub wait_vblank: fn(count: u32),
    /// The frame buffer shown (`SceDisplayFrameBuf` at the address).
    pub set_frame_buffer: fn(&mut GuestMemory, u32) -> u32,
    /// Open the guest path at the address with SceIo flags: a descriptor or an error code.
    pub file_open: fn(&mut GuestMemory, u32, u32) -> u32,
    /// `(fd, buf, size, offset)`: bytes read into guest memory, or an error code.
    pub file_pread: fn(&mut GuestMemory, u32, u32, u32, u64) -> u32,
    /// Close a descriptor: 0 or an error code.
    pub file_close: fn(u32) -> u32,
    /// `SceIoStat` of the guest path at the first address to the second: 0 or an error code.
    pub file_stat: fn(&mut GuestMemory, u32, u32) -> u32,
    /// `SceIoStat` of an open descriptor to the address: 0 or an error code.
    pub file_stat_fd: fn(&mut GuestMemory, u32, u32) -> u32,
    /// A dormant thread: `(name, entry, stack size)` → its UID or an error code.
    pub thread_create: fn(&mut GuestMemory, u32, u32, u32) -> u32,
    /// Start a dormant thread: `(uid, argument size, argument block)` → 0 or an error code.
    pub thread_start: fn(&mut GuestMemory, u32, u32, u32) -> u32,
    /// Wait for a thread's end: `(uid, status out, timeout)` → its exit status or an error code.
    pub thread_wait_end: fn(&mut GuestMemory, u32, u32, u32) -> u32,
    /// Delete a thread that is not running: 0 or an error code.
    pub thread_delete: fn(u32) -> u32,
    /// The video decoder (`SceAvcdec`'s arguments; each returns its result code).
    pub video: &'static Video,
    /// Save-data slots and files.
    pub savedata: &'static crate::savedata::Storage,
    /// Read from a file at its position: `(fd, buf, size)`.
    pub file_read: fn(&mut GuestMemory, u32, u32, u32) -> u32,
    /// Write to a file at its position: `(fd, buf, size)`.
    pub file_write: fn(&mut GuestMemory, u32, u32, u32) -> u32,
    /// Move a file's position: `(fd, offset, whence)`; the position or a sign-extended error.
    pub file_seek: fn(u32, i64, u32) -> u64,
    /// Open the directory at a guest path: a descriptor or an error.
    pub dir_open: fn(&mut GuestMemory, u32) -> u32,
    /// The next `SceIoDirent` to `out`: `(fd, out)`; 1, 0 at the end, or an error.
    pub dir_read: fn(&mut GuestMemory, u32, u32) -> u32,
    pub dir_close: fn(u32) -> u32,
    /// Write to a file at an offset, leaving its position: `(fd, buf, size, offset)`.
    pub file_pwrite: fn(&mut GuestMemory, u32, u32, u32, u64) -> u32,
    /// A change to the file system at guest paths (`to` only for a rename): 0 or an error.
    pub path_op: fn(&mut GuestMemory, PathOp, u32, u32) -> u32,
    /// Write a whole file at a guest path (`ux0:picture/...`); false if it could not.
    pub write_file: fn(&str, &[u8]) -> bool,
    /// `SceKernelThreadInfo` of a thread (0: the caller) to `info`: `(uid, info)`.
    pub thread_info: fn(&mut GuestMemory, u32, u32) -> u32,
    /// Load and start the module at a guest path; its uid, and 0 to `status` (if not null).
    pub load_module: fn(&mut GuestMemory, u32, u32) -> u32,
    /// The program's `SceProcessParam`.
    pub process_param: fn() -> u32,
    /// `SceKernelModuleInfo` of the module holding `addr` to `out`: `(addr, out)`.
    pub module_info: fn(&mut GuestMemory, u32, u32) -> u32,
    /// Run guest code at `entry` with `argument` on a new host thread named `name`, its stack
    /// ending at `stack_top` and `id` as its thread id; `done` gets its exit status. False if
    /// the thread could not start.
    #[allow(clippy::type_complexity)]
    pub spawn: fn(
        name: String,
        id: u32,
        entry: u32,
        argument: u32,
        stack_top: u32,
        done: Box<dyn FnOnce(u32) + Send>,
    ) -> bool,
}

/// The platform's AVC decoder, called with `SceAvcdec`'s arguments.
pub struct Video {
    /// `(type, const SceAvcdecQueryDecoderInfo *, SceAvcdecDecoderInfo *out)`.
    pub query_mem_size: fn(&mut GuestMemory, u32, u32, u32) -> u32,
    /// `(type, SceAvcdecCtrl *, const SceAvcdecQueryDecoderInfo *)`.
    pub create: fn(&mut GuestMemory, u32, u32, u32) -> u32,
    /// `(SceAvcdecCtrl *, const SceAvcdecAu *, SceAvcdecArrayPicture *)`.
    pub decode: fn(&mut GuestMemory, u32, u32, u32) -> u32,
    /// `(SceAvcdecCtrl *, SceAvcdecArrayPicture *)`.
    pub stop: fn(&mut GuestMemory, u32, u32) -> u32,
    /// `(SceAvcdecCtrl *)`: the room for one picture.
    pub available_size: fn(&mut GuestMemory, u32) -> u32,
    /// `(SceAvcdecCtrl *)`.
    pub delete: fn(&mut GuestMemory, u32) -> u32,
}

static PLATFORM: OnceLock<&'static Platform> = OnceLock::new();

/// File-system changes at guest paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathOp {
    Mkdir,
    Rmdir,
    Remove,
    Rename,
}

/// Called once by the boot layer, before the game runs.
pub fn install(platform: &'static Platform) {
    let _ = PLATFORM.set(platform);
}

pub(crate) fn platform() -> &'static Platform {
    PLATFORM
        .get()
        .expect("divax_native::kernel: the platform is not installed")
}

// ---- TLS -------------------------------------------------------------------------------------

/// The kernel's part of a thread's TLS area, right below the thread pointer: 0x100 word slots.
const KERNEL_TLS_SIZE: u32 = 0x800;

/// Kernel TLS slot `key` of the calling thread (`sceKernelGetTLSAddr`); 0 without a TLS area.
fn tls_slot(c: &Cpu, key: u32) -> u32 {
    if c.tpidruro == 0 || key >= 0x100 {
        0
    } else {
        c.tpidruro - KERNEL_TLS_SIZE + key * 4
    }
}

/// libc's dynamic TLS block: its slot, its generation counter, and the function that brings a
/// thread's block up to date.
const LIBC_TLS_KEY: u32 = 0x8c;
const LIBC_TLS_GENERATION: u32 = 0xb215_3768 + 8;
const LIBC_TLS_UPDATE: u32 = 0xb210_8d0a;

/// libc's `__tls_get_addr(tls_index *)` (`0xb2108e9c`): the module's block from the thread's
/// vector, plus the offset.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b2108e9c(c: &mut Cpu, m: &mut GuestMemory) {
    let index = c.r[0];
    c.r[0] = 0;
    let block = tls_slot(c, LIBC_TLS_KEY);
    if index == 0 || block == 0 {
        return;
    }
    if r32(m, block + 8) != r32(m, LIBC_TLS_GENERATION)
        && call(c, m, LIBC_TLS_UPDATE, &[block]) != 0
    {
        c.r[0] = 0;
        return;
    }
    let vector = r32(m, block);
    c.r[0] =
        r32(m, vector.wrapping_add(r32(m, index).wrapping_mul(4))).wrapping_add(r32(m, index + 4));
}

/// libfios2's thread id (`0xb22225a4`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b22225a4(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = thread_id();
}

// ---- the engine's timer ------------------------------------------------------------------------

/// A timer: start time (µs, `u64`) at `+0`, a scale (`f64`) at `+8`.
fn now(c: &mut Cpu) -> u64 {
    trace_time(c.r[14]);
    let t = process_micros();
    c.r[0] = t as u32;
    c.r[1] = (t >> 32) as u32;
    t
}

/// `DIVAX_TRACE_TIME=1`: count process-clock calls by return address and
/// report the busiest callers every 5000 calls, to learn which engine clocks
/// read the process time (the PV clock among them) per game.
fn trace_time(lr: u32) {
    use std::sync::{Mutex, OnceLock};
    use std::sync::atomic::{AtomicU64, Ordering};
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_TIME").is_some()) {
        return;
    }
    static COUNTS: OnceLock<Mutex<std::collections::HashMap<u32, u64>>> = OnceLock::new();
    static TOTAL: AtomicU64 = AtomicU64::new(0);
    let n = TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
    let counts = COUNTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    *counts.lock().unwrap_or_else(|e| e.into_inner()).entry(lr & !1).or_insert(0) += 1;
    if n % 5000 == 0 {
        // Report callers by calls since the last report, so a caller that only
        // runs while a song plays (a few dozen calls per report) is visible
        // next to the always-on ones, not buried under their totals.
        static PREV: OnceLock<Mutex<std::collections::HashMap<u32, u64>>> = OnceLock::new();
        let prev = PREV.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
        let cur = counts.lock().unwrap_or_else(|e| e.into_inner());
        let mut p = prev.lock().unwrap_or_else(|e| e.into_inner());
        let mut v: Vec<(u32, u64)> = cur
            .iter()
            .map(|(k, c)| (*k, c.saturating_sub(p.get(k).copied().unwrap_or(0))))
            .filter(|(_, d)| *d > 0)
            .collect();
        v.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
        let top: Vec<String> = v
            .iter()
            .take(8)
            .map(|(a, c)| format!("{a:#010x}:{c}"))
            .collect();
        eprintln!("[time-trace] total={n} delta {}", top.join(" "));
        *p = cur.clone();
    }
}

fn r64(m: &GuestMemory, a: u32) -> u64 {
    u64::from(r32(m, a)) | (u64::from(r32(m, a + 4)) << 32)
}

fn w64(m: &mut GuestMemory, a: u32, v: u64) {
    w32(m, a, v as u32);
    w32(m, a + 4, (v >> 32) as u32);
}

/// The elapsed time scaled, converted as the engine's code does: the magnitude in two saturated
/// 32-bit halves, then the sign.
fn scaled(elapsed: u64, scale: f64) -> u64 {
    let d = elapsed as i64;
    let sign = if d < 0 { -1.0 } else { 1.0 };
    let v = d.unsigned_abs() as f64 * sign * scale;
    let a = v.abs();
    let hi = (a * (1.0 / 4_294_967_296.0)) as u32;
    let lo = (a - f64::from(hi) * 4_294_967_296.0) as u32;
    let magnitude = (u64::from(hi) << 32) | u64::from(lo);
    if v.is_sign_negative() {
        magnitude.wrapping_neg()
    } else {
        magnitude
    }
}

/// `Timer::Timer(this)` (`0x8135c406`): started now, scale 1.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_8135c406(c: &mut Cpu, m: &mut GuestMemory) {
    let this = c.r[0];
    let t = now(c);
    w64(m, this, t);
    w64(m, this + 8, 1.0f64.to_bits());
    c.r[0] = this;
}

/// `Timer::reset(this)` (`0x8135c41e`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_8135c41e(c: &mut Cpu, m: &mut GuestMemory) {
    let this = c.r[0];
    let t = now(c);
    w64(m, this, t);
}

fn elapsed(c: &mut Cpu, m: &mut GuestMemory, restart: bool) {
    let (out, this) = (c.r[0], c.r[1]);
    let t = now(c);
    let scale = f64::from_bits(r64(m, this + 8));
    let v = scaled(t.wrapping_sub(r64(m, this)), scale);
    if restart {
        w64(m, this, t);
    }
    w64(m, out, v);
}

/// `Timer::elapsed(this) -> i64` (`0x8135c42c`, result through `r0`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_8135c42c(c: &mut Cpu, m: &mut GuestMemory) {
    elapsed(c, m, false);
}

/// `Timer::lap(this) -> i64` (`0x8135c4e6`): elapsed, and restarted.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_8135c4e6(c: &mut Cpu, m: &mut GuestMemory) {
    elapsed(c, m, true);
}

/// `sleep(this, milliseconds)` (`0x8133ec88`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_8133ec88(c: &mut Cpu, _: &mut GuestMemory) {
    let micros = c.r[1].wrapping_mul(1000);
    std::thread::sleep(Duration::from_micros(u64::from(micros)));
    c.r[0] = 0;
}

/// The engine's `Thread::sleep(const u64 *micros)` (`0x8135cefa`): sleeps when the time fits in
/// 32 bits, as the original, which hands the low word to the kernel and skips anything longer.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_8135cefa(c: &mut Cpu, m: &mut GuestMemory) {
    let (low, high) = (r32(m, c.r[0]), r32(m, c.r[0] + 4));
    c.r[0] = if high == 0 {
        std::thread::sleep(Duration::from_micros(u64::from(low)));
        0
    } else {
        low
    };
}

/// `sceKernelGetTLSAddr(key)`'s link in libc (`0xb213c20c`; errno and libc's other per-thread
/// words): the calling thread's kernel TLS slot.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b213c20c(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = tls_slot(c, c.r[0]);
}

/// libfios2's link to `sceKernelGetTLSAddr` (`0xb2223d38`); see [`g_b213c20c`].
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b2223d38(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = tls_slot(c, c.r[0]);
}

/// The return address of the refresh-rate query in the engine's PV clock (`0x810f30e0`), which
/// steps the dance and stage by the song's time and runs only while a song plays.
const SONG_CLOCK_CALL: u32 = 0x810f_3124;

/// The display's refresh rate in Hz (`0x81336dec`, in `s0`). A call from the PV clock also
/// marks a song as playing ([`divax_rt::system::song_playing`]), which is when frame rates above
/// 60 apply: the menus step their animations once a frame.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81336dec(c: &mut Cpu, _: &mut GuestMemory) {
    if c.r[14] & !1 == SONG_CLOCK_CALL {
        divax_rt::system::song_tick();
    }
    c.set_s(0, (platform().refresh_rate)().to_bits());
    c.r[0] = 0;
}

/// libfios2's link to the kernel clock (`sceKernelGetProcessTimeWide`'s import stub,
/// `0xb2223d28`), bound to the native clock. libfios2 reads it in the middle of its I/O
/// scheduler (about 250 times a second), so the link, not a wrapper, is what is replaced.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b2223d28(c: &mut Cpu, _: &mut GuestMemory) {
    now(c);
}

/// The engine's link to `sceKernelGetThreadId` (`0x81449320`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81449320(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = divax_rt::system::thread_id();
}

/// `DIVAX_TRACE_REFRESH=1`: count `sceKernelGetProcessTime(Wide)` calls by return
/// address, to learn which engine clocks read the process clock (and how often)
/// per game — the PV clock that only runs during a song is the song signal F/F2nd lack.
fn trace_process_time(lr: u32) {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_REFRESH").is_some()) {
        return;
    }
    static COUNTS: OnceLock<Mutex<HashMap<u32, u64>>> = OnceLock::new();
    static TOTAL: AtomicU64 = AtomicU64::new(0);
    let n = TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
    let counts = COUNTS.get_or_init(|| Mutex::new(HashMap::new()));
    *counts.lock().unwrap_or_else(|e| e.into_inner()).entry(lr & !1).or_insert(0) += 1;
    if n % 5000 == 0 {
        let mut v: Vec<(u32, u64)> = counts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(k, c)| (*k, *c))
            .collect();
        v.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
        let top: Vec<String> = v
            .iter()
            .take(8)
            .map(|(a, c)| format!("{a:#010x}:{c}"))
            .collect();
        eprintln!("[time-trace] total={n} top {}", top.join(" "));
    }
}

/// The engine's link to `sceKernelGetProcessTime(SceKernelSysClock *)` (`0x814493c0`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_814493c0(c: &mut Cpu, m: &mut GuestMemory) {
    trace_process_time(c.r[14]);
    let out = c.r[0];
    let t = now(c);
    if out != 0 {
        w32(m, out, t as u32);
        w32(m, out + 4, (t >> 32) as u32);
    }
    c.r[0] = 0;
}

/// The engine's link to `sceKernelGetProcessTimeWide` (`0x81449470`), as libfios2's.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81449470(c: &mut Cpu, _: &mut GuestMemory) {
    trace_process_time(c.r[14]);
    now(c);
}

// ---- threads -----------------------------------------------------------------------------------
//
// The engine's thread class (`0x8133538c` create, `0x813353ca` start, `0x8133523e` join,
// `0x8133529c` destroy), its job threads (around `0x8135cdae`) and libfios2's I/O threads reach the
// kernel through these links; the platform runs each guest thread on a host thread of its own.

/// `sceKernelCreateThread(name, entry, priority, stackSize, attr, affinity, opt)`: the engine's
/// link (`0x81449490`) and libfios2's (`0xb2223d68`). Priority and affinity are the host's.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81449490(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().thread_create)(m, c.r[0], c.r[1], c.r[3]);
}

/// `sceKernelStartThread(uid, argSize, argBlock)`: the engine's link (`0x814494e0`) and
/// libfios2's (`0xb2223dd8`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_814494e0(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().thread_start)(m, c.r[0], c.r[1], c.r[2]);
}

/// `sceKernelWaitThreadEnd(uid, int *status, SceUInt *timeout)`: the engine's link
/// (`0x814494b0`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_814494b0(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().thread_wait_end)(m, c.r[0], c.r[1], c.r[2]);
}

/// `sceKernelDeleteThread(uid)`: the engine's link (`0x81449590`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81449590(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (platform().thread_delete)(c.r[0]);
}

/// `sceKernelDelayThread(micros)`: the engine's link (`0x814495b0`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_814495b0(c: &mut Cpu, _: &mut GuestMemory) {
    std::thread::sleep(Duration::from_micros(u64::from(c.r[0])));
    c.r[0] = 0;
}

/// `sceKernelChangeThreadVfpException(clear, set)`: libfios2's link (`0xb2223ea8`). Host threads
/// keep the default floating-point exception mask.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b2223ea8(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0;
}

/// The engine and library functions this module replaces.
/// `sceSysmoduleLoadModule(id)` / `sceSysmoduleUnloadModule(id)`: the system libraries the game
/// asks for (the `SCE_SYSMODULE_*` ids, 0x1…0x4c in this game) are all linked in at boot, as
/// native code or recompiled modules, so loading and unloading only succeed. A null id is
/// refused, as by the system.
pub fn sysmodule(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = if c.r[0] == 0 {
        SYSMODULE_ERROR_INVALID_VALUE
    } else {
        0
    };
}

const SYSMODULE_ERROR_INVALID_VALUE: u32 = 0x805a_1000;

pub static ENGINE: &[(u32, divax_rt::exec::GuestFn)] = &[
    (0x8144_7850, sysmodule),
    (0x8144_7840, sysmodule),
    (0xb210_8e9c, g_b2108e9c),
    (0xb222_25a4, g_b22225a4),
    (0xb222_3d28, g_b2223d28),
    (0x8144_9320, g_81449320),
    (0x8144_9490, g_81449490),
    (0xb222_3d68, g_81449490),
    (0x8144_94e0, g_814494e0),
    (0xb222_3dd8, g_814494e0),
    (0x8144_94b0, g_814494b0),
    (0x8144_9590, g_81449590),
    (0x8144_95b0, g_814495b0),
    (0xb222_3ea8, g_b2223ea8),
    (0x8144_93c0, g_814493c0),
    (0x8144_9470, g_81449470),
    (0x8135_c406, g_8135c406),
    (0x8135_c41e, g_8135c41e),
    (0x8135_c42c, g_8135c42c),
    (0x8135_c4e6, g_8135c4e6),
    (0x8133_ec88, g_8133ec88),
    (0x8135_cefa, g_8135cefa),
    (0xb213_c20c, g_b213c20c),
    (0xb222_3d38, g_b2223d38),
    (0x8133_6dec, g_81336dec),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_time_truncates_toward_zero_with_sign() {
        assert_eq!(scaled(1000, 1.0), 1000);
        assert_eq!(scaled(1001, 0.5), 500);
        assert_eq!(scaled((-1001i64) as u64, 0.5), (-500i64) as u64);
        assert_eq!(scaled(1 << 40, 1.0), 1 << 40);
        assert_eq!(scaled(0, 2.0), 0);
    }

    #[test]
    fn engine_sleep_skips_times_past_32_bits() {
        let mut mem = GuestMemory::new(0x1000).unwrap();
        let mut c = Cpu::default();
        w32(&mut mem, 0x100, 5);
        w32(&mut mem, 0x104, 1);
        c.r[0] = 0x100;
        unsafe { g_8135cefa(&mut c, &mut mem) };
        assert_eq!(c.r[0], 5);
        w32(&mut mem, 0x104, 0);
        c.r[0] = 0x100;
        unsafe { g_8135cefa(&mut c, &mut mem) };
        assert_eq!(c.r[0], 0);
    }

    #[test]
    fn tls_slots_sit_below_the_thread_pointer() {
        let mut c = Cpu::default();
        assert_eq!(tls_slot(&c, 0x8c), 0);
        c.tpidruro = 0x8100_0800;
        assert_eq!(tls_slot(&c, 0), 0x8100_0000);
        assert_eq!(tls_slot(&c, 0x8c), 0x8100_0230);
        assert_eq!(tls_slot(&c, 0x100), 0);
    }
}
