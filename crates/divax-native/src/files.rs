//! Files: where libfios2, the engine's file system, reaches the platform.
//!
//! libfios2 does its I/O through a small platform layer of its own (`0xb0100b7c`…): one-line
//! wrappers around `sceIoOpen`, `sceIoPread`, `sceIoClose` and the stat calls, called from its
//! I/O scheduler. Their links (libfios2's import stubs) are bound to the platform's file system
//! here, as libfios2's clock is. The overlay check that asked the system for an overlay scheduler
//! before every request is replaced: there are no file overlays on this platform.

use divax_rt::{Cpu, GuestMemory, exec::GuestFn};

use crate::guest::stack_arg;
use crate::kernel::platform;

/// `sceIoOpen(path, flags, mode)`'s link in libfios2 (`0xb0123c68`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b0123c68(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().file_open)(m, c.r[0], c.r[1]);
}

/// `sceIoPread(fd, buf, size, offset)`'s link in libfios2 (`0xb0123c38`): the 64-bit offset is on
/// the stack.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b0123c38(c: &mut Cpu, m: &mut GuestMemory) {
    let offset = u64::from(stack_arg(c, m, 0)) | u64::from(stack_arg(c, m, 1)) << 32;
    c.r[0] = (platform().file_pread)(m, c.r[0], c.r[1], c.r[2], offset);
}

/// `sceIoClose(fd)`'s link in libfios2 (`0xb0123e38`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b0123e38(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (platform().file_close)(c.r[0]);
}

/// `sceIoGetstat(path, stat)`'s link in libfios2 (`0xb0123d48`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b0123d48(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().file_stat)(m, c.r[0], c.r[1]);
}

/// `sceIoGetstatByFd(fd, stat)`'s link in libfios2 (`0xb0123c58`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b0123c58(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().file_stat_fd)(m, c.r[0], c.r[1]);
}

/// libfios2's overlay check (`0xb0100fec`): whether a request should go through the system's
/// overlay scheduler. Never: this platform has no file overlays.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b0100fec(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0;
}

/// libfios2's links to `sceAppMgrIsGameProgram` (`0xb0123ed8`) and
/// `sceFiosOverlayThreadSetDisabled02` (`0xb0123b08`): the program is the game, and there are no
/// overlays to turn off for a thread.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b0123ed8(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0;
}

/// See [`g_b0123ed8`].
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_b0123b08(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0;
}

pub static ENGINE: &[(u32, GuestFn)] = &[
    (0xb012_3ed8, g_b0123ed8),
    (0xb012_3b08, g_b0123b08),
    (0xb012_3c68, g_b0123c68),
    (0xb012_3c38, g_b0123c38),
    (0xb012_3e38, g_b0123e38),
    (0xb012_3d48, g_b0123d48),
    (0xb012_3c58, g_b0123c58),
    (0xb010_0fec, g_b0100fec),
];
