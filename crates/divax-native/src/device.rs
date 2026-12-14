//! The engine's input and display: where it reads the controller and the touch panels, waits for
//! the display, shows a frame, and polls the system's events and dialogs.
//!
//! The display wait and frame buffer go through the engine's own small wrappers, which are
//! replaced. The controller and touch reads sit inside the engine's large input functions, so
//! their links (import stubs, one caller each) are bound to the platform instead.

use divax_rt::{Cpu, GuestMemory, exec::GuestFn};

use crate::guest::{r32, w32, with_frame};
use crate::kernel::platform;

/// `sceCtrlPeekBufferPositive`'s link in the engine (`0x81447540`; called from `0x81283340`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81447540(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().ctrl_read)(m, c.r[0], c.r[1], c.r[2]);
}

/// `sceTouchRead`'s link in the engine (`0x81447570`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81447570(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().touch_read)(m, c.r[0], c.r[1], c.r[2]);
}

/// `sceTouchPeek`'s link in the engine (`0x814475a0`): the same samples as a read.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_814475a0(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().touch_read)(m, c.r[0], c.r[1], c.r[2]);
}

/// `Display::waitVblank(count)` (`0x81367230`), on the display queue's thread.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81367230(c: &mut Cpu, _: &mut GuestMemory) {
    (platform().wait_vblank)(c.r[0]);
    c.r[0] = 0;
}

/// `sceDisplayWaitVblankStart(void)`: waits a single vertical blank without reading `r0` garbage.
pub fn wait_vblank_start(c: &mut Cpu, _: &mut GuestMemory) {
    (platform().wait_vblank)(1);
    c.r[0] = 0;
}

/// `Display::show(const Frame *)` (`0x81367238`): the frame is base `+0`, width `+4`, height
/// `+8`, pitch `+0xc`, pixel format `+0x10`, shown at the next vertical blank.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81367238(c: &mut Cpu, m: &mut GuestMemory) {
    let frame = c.r[0];
    let [base, width, height, pitch, format] = [0, 4, 8, 12, 16].map(|o| r32(m, frame + o));
    let code = with_frame(c, 0x18, |_, buffer| {
        for (i, v) in [0x18, base, pitch, format, width, height]
            .into_iter()
            .enumerate()
        {
            w32(m, buffer + 4 * i as u32, v);
        }
        (platform().set_frame_buffer)(m, buffer)
    });
    c.r[0] = code;
}

/// `App::pollSystemEvents()` (`0x81336d6a`): handles the system's pending events (suspend,
/// resume …) and returns 0. This platform sends the game none.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81336d6a(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0;
}

/// `Dialog::update()` (`0x81284dcc`): lets a system dialog draw over the current display buffer.
/// This platform draws no system dialogs over the game's frame.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81284dcc(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0;
}

// ---- video decoder -----------------------------------------------------------------------------
//
// The engine's movie player calls the AVC decoder through these links: set-up around
// `0x8128b2d8`, the decode loop around `0x8128c81c`, stop at `0x8128c270`, tear-down at
// `0x8128b89a`. They go straight to the platform's decoder.

/// `sceAvcdecQueryDecoderMemSize`'s link (`0x814474b0`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_814474b0(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().video.query_mem_size)(m, c.r[0], c.r[1], c.r[2]);
}

/// `sceAvcdecCreateDecoder`'s link (`0x814474d0`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_814474d0(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().video.create)(m, c.r[0], c.r[1], c.r[2]);
}

/// `sceAvcdecDecode`'s link (`0x814474c0`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_814474c0(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().video.decode)(m, c.r[0], c.r[1], c.r[2]);
}

/// `sceAvcdecDecodeStop`'s link (`0x814474a0`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_814474a0(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().video.stop)(m, c.r[0], c.r[1]);
}

/// `sceAvcdecDecodeAvailableSize`'s link (`0x81447480`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81447480(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().video.available_size)(m, c.r[0]);
}

/// `sceAvcdecDeleteDecoder`'s link (`0x81447490`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_81447490(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().video.delete)(m, c.r[0]);
}

/// `sceVideodecInitLibrary` and `sceVideodecTermLibrary`'s links (`0x814474e0`, `0x81447470`):
/// the platform's decoder needs no library set-up.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[cfg_attr(feature = "game-divax", unsafe(no_mangle))]
pub unsafe fn g_814474e0(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0;
}

pub static ENGINE: &[(u32, GuestFn)] = &[
    (0x8144_74b0, g_814474b0),
    (0x8144_74d0, g_814474d0),
    (0x8144_74c0, g_814474c0),
    (0x8144_74a0, g_814474a0),
    (0x8144_7480, g_81447480),
    (0x8144_7490, g_81447490),
    (0x8144_74e0, g_814474e0),
    (0x8144_7470, g_814474e0),
    (0x8144_7540, g_81447540),
    (0x8144_7570, g_81447570),
    (0x8144_75a0, g_814475a0),
    (0x8136_7230, g_81367230),
    (0x8136_7238, g_81367238),
    (0x8133_6d6a, g_81336d6a),
    (0x8128_4dcc, g_81284dcc),
];
