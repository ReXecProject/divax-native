//! Files: where libfios2, the engine's file system, reaches the platform.
//!
//! libfios2 does its I/O through a small platform layer of its own (`0xb2200b7c`…): one-line
//! wrappers around `sceIoOpen`, `sceIoPread`, `sceIoClose` and the stat calls, called from its
//! I/O scheduler. Their links (libfios2's import stubs) are bound to the platform's file system
//! here, as libfios2's clock is. The overlay check that asked the system for an overlay scheduler
//! before every request is replaced: there are no file overlays on this platform.

use divax_rt::{Cpu, GuestMemory, exec::GuestFn};

use crate::guest::stack_arg;
use crate::kernel::platform;

/// `sceIoOpen(path, flags, mode)`'s link in libfios2 (`0xb2223c68`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b2223c68(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().file_open)(m, c.r[0], c.r[1]);
}

/// `sceIoPread(fd, buf, size, offset)`'s link in libfios2 (`0xb2223c38`): the 64-bit offset is on
/// the stack.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b2223c38(c: &mut Cpu, m: &mut GuestMemory) {
    let offset = u64::from(stack_arg(c, m, 0)) | u64::from(stack_arg(c, m, 1)) << 32;
    c.r[0] = (platform().file_pread)(m, c.r[0], c.r[1], c.r[2], offset);
}

/// `sceIoClose(fd)`'s link in libfios2 (`0xb2223e38`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b2223e38(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (platform().file_close)(c.r[0]);
}

/// `sceIoGetstat(path, stat)`'s link in libfios2 (`0xb2223d48`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b2223d48(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().file_stat)(m, c.r[0], c.r[1]);
}

/// `sceIoGetstatByFd(fd, stat)`'s link in libfios2 (`0xb2223c58`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b2223c58(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().file_stat_fd)(m, c.r[0], c.r[1]);
}

/// libfios2's overlay check (`0xb2200fec`): whether a request should go through the system's
/// overlay scheduler. Never: this platform has no file overlays.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b2200fec(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0;
}

/// libfios2's links to `sceAppMgrIsGameProgram` (`0xb2223ed8`) and
/// `sceFiosOverlayThreadSetDisabled02` (`0xb2223b08`): the program is the game, and there are no
/// overlays to turn off for a thread.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b2223ed8(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0;
}

/// See [`g_b2223ed8`].
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b2223b08(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0;
}

pub static ENGINE: &[(u32, GuestFn)] = &[
    (0xb222_3ed8, g_b2223ed8),
    (0xb222_3b08, g_b2223b08),
    (0xb222_3c68, g_b2223c68),
    (0xb222_3c38, g_b2223c38),
    (0xb222_3e38, g_b2223e38),
    (0xb222_3d48, g_b2223d48),
    (0xb222_3c58, g_b2223c58),
    (0xb220_0fec, g_b2200fec),
];
