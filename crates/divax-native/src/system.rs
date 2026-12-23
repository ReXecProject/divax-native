//! The rest of the system layer the engine and its libraries reach, native: start-up queries of
//! libc and libfios2 (standard streams, process parameters, module info, the thread event
//! handler, libc's malloc lock), the engine's direct file and directory calls, input set-up
//! (controller sampling mode, touch panels), trophies and the NP start-up, and the calls that
//! only switch off what this platform does not have (screenshots, power modes, camera,
//! coredumps).
//!
//! Each engine or library link is bound here ([`ENGINE`]); the boot layer's import table points
//! at the same functions where it has them.

use std::sync::atomic::{AtomicU32, Ordering};

use divax_rt::{Cpu, GuestMemory, exec::GuestFn};

use crate::guest::{stack_arg, w32};
use crate::kernel::platform;
use crate::savedata::DIALOG;

/// The id of the game's process.
pub const PROCESS_ID: u32 = 0x0010_0005;
/// Standard input, output and error descriptors.
pub const STDIN: u32 = 0x0F00_0000;
pub const STDOUT: u32 = 0x0F00_0002;
pub const STDERR: u32 = 0x0F00_0004;
/// The common-dialog kind of the trophy setup dialog (see [`DIALOG`]).
pub const DIALOG_TROPHY: u32 = 6;

const COMMON_DIALOG_ERROR_BUSY: u32 = 0x8002_0401;
const COMMON_DIALOG_ERROR_NOT_RUNNING: u32 = 0x8002_0404;
const DIALOG_FINISHED: u32 = 2;
const TOUCH_ERROR_INVALID_ARG: u32 = 0x8070_0001;
const ERRNO_EINVAL: u32 = 0x8001_0016;

/// The controller's sampling mode (`sceCtrlSetSamplingMode`).
pub static SAMPLING_MODE: AtomicU32 = AtomicU32::new(0);

/// Calls with nothing to do on this platform, which succeed.
pub fn zero(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0;
}

// ---- libc and libfios2 start-up ------------------------------------------------------------

pub fn stdin(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = STDIN;
}

pub fn stdout(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = STDOUT;
}

pub fn stderr(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = STDERR;
}

pub fn process_id(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = PROCESS_ID;
}

/// `sceKernelGetProcessParam()`: the program's `SceProcessParam`.
pub fn process_param(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (platform().process_param)();
}

/// `sceKernelGetModuleInfoByAddr(addr, info)`.
pub fn module_info(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().module_info)(m, c.r[0], c.r[1]);
}

/// `sceKernelRegisterThreadEventHandler(...)`: libc's thread start and exit handler. Threads here
/// set up their own TLS, so the handler is never called; the handler's id.
pub fn register_thread_event_handler(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0x0050_0001;
}

/// `sceFiosOverlayGetList02(pid, minOrder, maxOrder, ids, maxIds, count)`: no overlays.
pub fn overlay_list(c: &mut Cpu, m: &mut GuestMemory) {
    let count = stack_arg(c, m, 1);
    if count != 0 {
        w32(m, count, 0);
    }
    c.r[0] = 0;
}

// ---- memory --------------------------------------------------------------------------------

/// `void *sceClibMemset(void *dst, int value, SceSize n)`.
pub fn memset(c: &mut Cpu, m: &mut GuestMemory) {
    let (dst, value, n) = (c.r[0], c.r[1] as u8, c.r[2]);
    let _ = m.write_bytes(dst, &vec![value; n as usize]);
}

/// `sceClibMemmove(dst, src, n)` and `sceClibMemcpy_safe`: a copy that allows the ranges to
/// overlap.
pub fn memmove(c: &mut Cpu, m: &mut GuestMemory) {
    let (dst, src, n) = (c.r[0], c.r[1], c.r[2]);
    if let Some(bytes) = m.read_bytes(src, n) {
        let _ = m.write_bytes(dst, &bytes);
    }
}

// ---- files and directories -----------------------------------------------------------------

pub fn open(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().file_open)(m, c.r[0], c.r[1]);
}

pub fn close(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (platform().file_close)(c.r[0]);
}

pub fn read(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().file_read)(m, c.r[0], c.r[1], c.r[2]);
}

pub fn write(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().file_write)(m, c.r[0], c.r[1], c.r[2]);
}

/// `sceIoPread(fd, buf, size, offset)`: the 64-bit offset is on the stack.
pub fn pread(c: &mut Cpu, m: &mut GuestMemory) {
    let offset = u64::from(stack_arg(c, m, 0)) | (u64::from(stack_arg(c, m, 1)) << 32);
    c.r[0] = (platform().file_pread)(m, c.r[0], c.r[1], c.r[2], offset);
}

/// `SceOff sceIoLseek(fd, offset, whence)`: the offset in r2:r3, whence on the stack, the result
/// in r0:r1.
pub fn lseek(c: &mut Cpu, m: &mut GuestMemory) {
    let offset = (u64::from(c.r[2]) | (u64::from(c.r[3]) << 32)) as i64;
    let value = (platform().file_seek)(c.r[0], offset, stack_arg(c, m, 0));
    c.r[0] = value as u32;
    c.r[1] = (value >> 32) as u32;
}

pub fn getstat(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().file_stat)(m, c.r[0], c.r[1]);
}

pub fn dopen(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().dir_open)(m, c.r[0]);
}

pub fn dread(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().dir_read)(m, c.r[0], c.r[1]);
}

pub fn dclose(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (platform().dir_close)(c.r[0]);
}

// ---- input set-up --------------------------------------------------------------------------

/// `sceCtrlSetSamplingMode(mode)`: the previous mode.
pub fn ctrl_set_sampling_mode(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = SAMPLING_MODE.swap(c.r[0], Ordering::Relaxed);
}

/// The `SceTouchPanelInfo` of a port: the active area (front 1920×1088, back 1920×782 from
/// y 108), its copy as the display area, force range 1…128.
pub fn touch_panel_info(port: u32) -> Option<[u8; 0x30]> {
    let area: [i16; 4] = match port {
        0 => [0, 0, 1919, 1087],
        1 => [0, 108, 1919, 889],
        _ => return None,
    };
    let mut out = [0u8; 0x30];
    for (i, v) in area.iter().chain(area.iter()).enumerate() {
        out[2 * i..2 * i + 2].copy_from_slice(&v.to_le_bytes());
    }
    out[16] = 1;
    out[17] = 128;
    Some(out)
}

/// `sceTouchGetPanelInfo(port, info)`.
pub fn touch_get_panel_info(c: &mut Cpu, m: &mut GuestMemory) {
    let (port, info) = (c.r[0], c.r[1]);
    c.r[0] = match touch_panel_info(port) {
        Some(bytes) if info != 0 && m.write_bytes(info, &bytes).is_some() => 0,
        _ => TOUCH_ERROR_INVALID_ARG,
    };
}

// ---- trophies and NP -----------------------------------------------------------------------

/// `sceNpTrophyCreateContext(context *, ...)` and `sceNpTrophyCreateHandle(handle *)`: 1.
pub fn trophy_create(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = if c.r[0] == 0 {
        ERRNO_EINVAL
    } else {
        w32(m, c.r[0], 1);
        0
    };
}

/// `sceNpTrophyUnlockTrophy(context, handle, trophyId, int *platinumId)`: unlocked; no platinum
/// follows (-1).
pub fn trophy_unlock(c: &mut Cpu, m: &mut GuestMemory) {
    let (id, platinum) = (c.r[2], c.r[3]);
    eprintln!("[trophy] trophy {id} unlocked");
    if platinum != 0 {
        w32(m, platinum, u32::MAX);
    }
    c.r[0] = 0;
}

/// `sceNpTrophyGetTrophyUnlockState(context, handle, flags, unsigned *count)`: none unlocked
/// (a 128-bit flag array).
pub fn trophy_unlock_state(c: &mut Cpu, m: &mut GuestMemory) {
    let (flags, count) = (c.r[2], c.r[3]);
    if flags != 0 {
        let _ = m.write_bytes(flags, &[0u8; 16]);
    }
    if count != 0 {
        w32(m, count, 0);
    }
    c.r[0] = 0;
}

/// `sceNpTrophyGetGameInfo(ctx, handle, SceNpTrophyGameDetails *details, SceNpTrophyGameData *data)`:
/// zero-fills whichever structs the caller provided while preserving their leading `size` fields.
pub fn trophy_get_game_info(c: &mut Cpu, m: &mut GuestMemory) {
    for ptr in [c.r[2], c.r[3]] {
        if ptr == 0 {
            continue;
        }
        let size = m.read_u32(ptr).unwrap_or(0).min(0x400);
        if size > 4 {
            let zeros = vec![0u8; (size - 4) as usize];
            let _ = m.write_bytes(ptr.wrapping_add(4), &zeros);
        }
    }
    c.r[0] = 0;
}

/// `sceNpTrophySetupDialogInit(param)`: the dialog finishes at once.
pub fn trophy_dialog_init(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = match DIALOG.compare_exchange(0, DIALOG_TROPHY, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => 0,
        Err(_) => COMMON_DIALOG_ERROR_BUSY,
    };
}

pub fn trophy_dialog_status(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = if DIALOG.load(Ordering::Acquire) == DIALOG_TROPHY {
        DIALOG_FINISHED
    } else {
        0
    };
}

/// `sceNpTrophySetupDialogGetResult(result)`: result 0.
pub fn trophy_dialog_result(c: &mut Cpu, m: &mut GuestMemory) {
    if DIALOG.load(Ordering::Acquire) != DIALOG_TROPHY {
        c.r[0] = COMMON_DIALOG_ERROR_NOT_RUNNING;
        return;
    }
    if c.r[0] != 0 {
        w32(m, c.r[0], 0);
    }
    c.r[0] = 0;
}

pub fn trophy_dialog_term(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = match DIALOG.compare_exchange(DIALOG_TROPHY, 0, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => 0,
        Err(_) => COMMON_DIALOG_ERROR_NOT_RUNNING,
    };
}

/// `sceNpGetServiceState(state *)`: signed out (1).
pub fn np_service_state(c: &mut Cpu, m: &mut GuestMemory) {
    if c.r[0] != 0 {
        w32(m, c.r[0], 1);
    }
    c.r[0] = 0;
}

/// `sceNpManagerGetNpId(SceNpId *)`: a local id (36 bytes: online id, options with the platform
/// "psp2", reserved).
pub fn np_id(c: &mut Cpu, m: &mut GuestMemory) {
    let mut id = [0u8; 36];
    id[..5].copy_from_slice(b"DivaX");
    id[20..24].copy_from_slice(b"psp2");
    let _ = m.write_bytes(c.r[0], &id);
    c.r[0] = 0;
}

/// `sceAppUtilSystemParamGetString(paramId, buf, bufSize)`: writes an empty NUL-terminated string.
pub fn app_util_system_param_get_string(c: &mut Cpu, m: &mut GuestMemory) {
    let (buf, buf_size) = (c.r[1], c.r[2]);
    if buf != 0 && buf_size > 0 {
        let _ = m.write_u8(buf, 0);
    }
    c.r[0] = 0;
}
/// no restriction.
pub fn np_no_restriction(c: &mut Cpu, m: &mut GuestMemory) {
    for p in [c.r[0], c.r[1]] {
        if p != 0 {
            w32(m, p, 0);
        }
    }
    c.r[0] = 0;
}

/// The engine's (eboot) and its libraries' (libc, libfios2) links bound here.
pub static ENGINE: &[(u32, GuestFn)] = &[
    // libc
    (0xb213_c33c, stdin),
    (0xb213_c34c, stdout),
    (0xb213_c36c, stderr),
    (0xb213_c2dc, process_param),
    (0xb213_c23c, module_info),
    (0xb213_c19c, register_thread_event_handler),
    (0xb213_c24c, crate::sync::create_lw_mutex),
    (0xb213_c17c, crate::sync::lock_lw_mutex),
    (0xb213_c1dc, crate::sync::unlock_lw_mutex),
    (0xb213_c18c, crate::sync::create_lw_cond),
    // libfios2
    (0xb222_3e88, process_id),
    (0xb222_3ad8, overlay_list),
    // memory
    (0x8144_93e0, memset),
    (0x8144_9410, memmove),
    (0x8144_9360, memmove),
    // files
    (0x8144_93f0, open),
    (0x8144_9530, close),
    (0x8144_9540, read),
    (0x8144_9510, write),
    (0x8144_93d0, pread),
    (0x8144_9430, lseek),
    (0x8144_9480, getstat),
    (0x8144_9460, dopen),
    (0x8144_9440, dread),
    (0x8144_9520, dclose),
    // input
    (0x8144_7530, ctrl_set_sampling_mode),
    (0x8144_7560, touch_get_panel_info),
    (0x8144_7580, zero), // sceTouchSetSamplingState
    (0x8144_7590, zero), // sceTouchEnableTouchForce
    // trophies and NP
    (0x8144_8030, zero), // sceNpTrophyInit
    (0x8144_8070, zero), // sceNpTrophyTerm
    (0x8144_8080, trophy_create),
    (0x8144_8040, trophy_create),
    (0x8144_8050, zero), // sceNpTrophyDestroyContext
    (0x8144_80a0, zero), // sceNpTrophyDestroyHandle
    (0x8144_8060, trophy_unlock),
    (0x8144_8090, trophy_unlock_state),
    (0x8144_7980, trophy_dialog_init),
    (0x8144_7a00, trophy_dialog_status),
    (0x8144_7a30, trophy_dialog_result),
    (0x8144_79a0, trophy_dialog_term),
    (0x8144_7d80, zero), // sceNpInit
    (0x8144_7d90, zero), // sceNpTerm
    (0x8144_7fe0, zero), // sceNpActivityInit
    (0x8144_7fd0, zero), // sceNpActivityTerm
    (0x8144_7de0, zero), // sceNpAuthInit
    (0x8144_7df0, zero), // sceNpAuthTerm
    (0x8144_7e10, zero), // sceNpBasicInit
    (0x8144_7e00, zero), // sceNpBasicTerm
    (0x8144_7db0, np_service_state),
    (0x8144_7da0, np_id),
    (0x8144_7dc0, np_no_restriction),
    (0x8144_7dd0, np_no_restriction),
    // what this platform does not have
    (0x8144_80b0, zero), // sceScreenShotDisable
    (0x8144_80d0, zero), // sceScreenShotEnable
    (0x8144_80c0, zero), // sceScreenShotSetOverlayImage
    (0x8144_8100, zero), // scePowerSetConfigurationMode
    (0x8144_9550, zero), // sceKernelPowerTick
    (0x8144_7c10, zero), // sceCameraIsActive: not active
    (0x8144_8110, zero), // sceCoredumpRegisterCoredumpHandler
    (0x8144_8120, zero), // sceCoredumpUnregisterCoredumpHandler
    (0x8144_8130, zero), // sceCoredumpWriteUserData
    (0x8144_8140, zero), // sceAudiodecInitLibrary
    (0x8144_8150, zero), // sceAudiodecTermLibrary
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touch_panels_and_trophy_dialog() {
        let front = touch_panel_info(0).unwrap();
        assert_eq!(i16::from_le_bytes([front[6], front[7]]), 1087);
        assert_eq!(touch_panel_info(2), None);

        let mut mem = GuestMemory::new(0x1000).unwrap();
        let mut c = Cpu::new();
        trophy_dialog_status(&mut c, &mut mem);
        assert_eq!(c.r[0], 0);
        trophy_dialog_init(&mut c, &mut mem);
        assert_eq!(c.r[0], 0);
        trophy_dialog_init(&mut c, &mut mem);
        assert_eq!(c.r[0], COMMON_DIALOG_ERROR_BUSY);
        trophy_dialog_status(&mut c, &mut mem);
        assert_eq!(c.r[0], DIALOG_FINISHED);
        c.r[0] = 0x100;
        trophy_dialog_result(&mut c, &mut mem);
        assert_eq!(c.r[0], 0);
        trophy_dialog_term(&mut c, &mut mem);
        assert_eq!((c.r[0], DIALOG.load(Ordering::Acquire)), (0, 0));
    }
}
