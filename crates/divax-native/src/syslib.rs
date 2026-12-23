//! The system calls the game's libraries (libc, libfios2) and the engine still make that are
//! neither a subsystem of their own nor hot: thread and file calls of the libraries, libc's
//! time and printf hooks, process exit and asserts, the system dialogs, network, camera and
//! motion start-up, and every import the game can no longer reach.
//!
//! Each link is bound here ([`ENGINE`]); together with the other subsystems no import stub is
//! left to anything but native code.

use std::sync::OnceLock;
use std::sync::atomic::Ordering;

use divax_rt::exec::{self, GuestFn, Stop};
use divax_rt::{Cpu, GuestMemory};

use crate::guest::abi::{arg, cstr, read_u32, text, write, write_u32};
use crate::kernel::platform;
use crate::savedata::DIALOG;
use crate::system::zero;

const KERNEL_ERROR_INVALID_ARGUMENT: u32 = 0x8002_0003;
const COMMON_DIALOG_ERROR_BUSY: u32 = 0x8002_0401;
const COMMON_DIALOG_ERROR_NOT_RUNNING: u32 = 0x8002_0404;
const DIALOG_FINISHED: u32 = 2;
/// The default priority of a thread.
pub const DEFAULT_PRIORITY: u32 = 0x1000_0100;

// ---- threads -------------------------------------------------------------------------------

/// `sceKernelCreateThread(name, entry, priority, stackSize, attr, cpuAffinity, opt)`.
pub fn create_thread(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().thread_create)(m, c.r[0], c.r[1], c.r[3]);
}

/// `sceKernelStartThread(uid, argSize, argBlock)`.
pub fn start_thread(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().thread_start)(m, c.r[0], c.r[1], c.r[2]);
}

/// `sceKernelWaitThreadEnd(uid, status *, timeout *)`.
pub fn wait_thread_end(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().thread_wait_end)(m, c.r[0], c.r[1], c.r[2]);
}

pub fn delete_thread(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = (platform().thread_delete)(c.r[0]);
}

/// `sceKernelExitThread(status)` and `sceKernelExitDeleteThread(status)`.
pub fn exit_thread(c: &mut Cpu, _: &mut GuestMemory) {
    exec::stop(Stop::ThreadExit { status: c.r[0] })
}

/// `sceKernelGetThreadInfo(uid, info)`.
pub fn thread_info(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().thread_info)(m, c.r[0], c.r[1]);
}

/// Priorities are not modelled: every thread has the default.
pub fn thread_priority(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = DEFAULT_PRIORITY;
}

/// `sceKernelGetSystemTimeWide()`: microseconds since the process started, in r0:r1.
pub fn system_time_wide(c: &mut Cpu, _: &mut GuestMemory) {
    let micros = divax_rt::system::process_micros();
    c.r[0] = micros as u32;
    c.r[1] = (micros >> 32) as u32;
}

// ---- process -------------------------------------------------------------------------------

pub fn exit_process(c: &mut Cpu, _: &mut GuestMemory) {
    exec::stop(Stop::Exit { code: c.r[0] })
}

/// `sceKernelCallAbortHandler()`: libc's `abort`.
pub fn abort(_: &mut Cpu, _: &mut GuestMemory) {
    exec::stop(Stop::Exit { code: 0x8000_0000 })
}

/// `__stack_chk_fail()`: the caller's stack guard was overwritten.
pub fn stack_chk_fail(c: &mut Cpu, _: &mut GuestMemory) {
    exec::stop(Stop::Fault {
        at: c.r[14] & !1,
        addr: c.r[13],
    })
}

/// `sceDbgAssertionHandler(file, line, stop, component, format, ...)`: reported, and the
/// program goes on.
pub fn assertion(c: &mut Cpu, m: &mut GuestMemory) {
    let line = c.r[1];
    let file = text(c, m, c.r[0], 256);
    let format = arg(c, m, 4);
    let message = text(c, m, format, 256);
    eprintln!("[assert] {file}:{line}: {message}");
    c.r[0] = 0;
}

/// `sceKernelLoadStartModule(path, args, argp, flags, opt, status *)`.
pub fn load_start_module(c: &mut Cpu, m: &mut GuestMemory) {
    let status = arg(c, m, 5);
    c.r[0] = (platform().load_module)(m, c.r[0], status);
}

// ---- libc's hooks ----------------------------------------------------------------------------

/// `sceClibPrintf(format, ...)`: the format string itself to the host's standard error.
pub fn printf(c: &mut Cpu, m: &mut GuestMemory) {
    let t = text(c, m, c.r[0], 1024);
    eprint!("[guest] {t}");
    c.r[0] = t.len() as u32;
}

/// `sceClibSnprintf(out, n, format, ...)`: the format string itself, cut to `n`.
pub fn snprintf(c: &mut Cpu, m: &mut GuestMemory) {
    let (out, n, format) = (c.r[0], c.r[1], c.r[2]);
    let mut t = cstr(c, m, format, 1024);
    let len = t.len() as u32;
    if n > 0 {
        t.truncate(n as usize - 1);
        t.push(0);
        write(c, m, out, &t);
    }
    c.r[0] = len;
}

fn unix_secs() -> i64 {
    (crate::rtc::unix_micros() / 1_000_000) as i64
}

/// `struct tm` (nine ints) of seconds since 1970, UTC.
pub fn tm_of(secs: i64) -> [u8; 36] {
    use crate::rtc::{UNIX_EPOCH_TICKS, date_time, tick};
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let date = date_time(UNIX_EPOCH_TICKS.wrapping_add_signed(secs * 1_000_000));
    let h = |i: usize| i32::from(u16::from_le_bytes([date[i], date[i + 1]]));
    let (year, month, day) = (h(0), h(2), h(4));
    let mut d = [0u8; 16];
    d[0..2].copy_from_slice(&(year as u16).to_le_bytes());
    d[2..4].copy_from_slice(&1u16.to_le_bytes());
    d[4..6].copy_from_slice(&1u16.to_le_bytes());
    let jan1 = tick(&d);
    let yday =
        ((UNIX_EPOCH_TICKS as i64 + days * 86_400_000_000 - jan1 as i64) / 86_400_000_000) as i32;
    let wday = (days + 4).rem_euclid(7) as i32; // 1970-01-01 was a Thursday
    let fields = [
        (rem % 60) as i32,
        (rem / 60 % 60) as i32,
        (rem / 3600) as i32,
        day,
        month - 1,
        year - 1900,
        wday,
        yday,
        0,
    ];
    let mut out = [0u8; 36];
    for (i, f) in fields.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&f.to_le_bytes());
    }
    out
}

/// `sceKernelLibcTime(time_t *)`: 32-bit seconds since 1970.
pub fn libc_time(c: &mut Cpu, m: &mut GuestMemory) {
    let secs = unix_secs() as u32;
    if c.r[0] != 0 {
        write_u32(c, m, c.r[0], secs);
    }
    c.r[0] = secs;
}

/// `sceKernelLibcGettimeofday(timeval *, timezone *)`: UTC, no offset.
pub fn libc_gettimeofday(c: &mut Cpu, m: &mut GuestMemory) {
    let (tv, tz) = (c.r[0], c.r[1]);
    let micros = crate::rtc::unix_micros();
    if tv != 0 {
        write_u32(c, m, tv, (micros / 1_000_000) as u32);
        write_u32(c, m, tv + 4, (micros % 1_000_000) as u32);
    }
    if tz != 0 {
        write(c, m, tz, &[0u8; 8]);
    }
    c.r[0] = 0;
}

/// `sceKernelLibcMktime(struct tm *, time_t *)`: normalises the date in place.
pub fn libc_mktime(c: &mut Cpu, m: &mut GuestMemory) {
    let (date, out) = (c.r[0], c.r[1]);
    if date == 0 {
        c.r[0] = KERNEL_ERROR_INVALID_ARGUMENT;
        return;
    }
    let f = |i: u32| m.read_u32(date + 4 * i).unwrap_or(0) as i32;
    let mut year = f(5);
    if year < 1900 {
        year += 1900;
    }
    // Months beyond 0..11 roll into years, as mktime does.
    let month0 = f(4);
    let (year, month0) = (year + month0.div_euclid(12), month0.rem_euclid(12));
    let mut d = [0u8; 16];
    d[0..2].copy_from_slice(&(year as u16).to_le_bytes());
    d[2..4].copy_from_slice(&((month0 + 1) as u16).to_le_bytes());
    d[4..6].copy_from_slice(&1u16.to_le_bytes());
    let first = (crate::rtc::tick(&d) as i64 - crate::rtc::UNIX_EPOCH_TICKS as i64) / 1_000_000;
    let secs = first
        + i64::from(f(3) - 1) * 86_400
        + i64::from(f(2)) * 3600
        + i64::from(f(1)) * 60
        + i64::from(f(0));
    if out != 0 {
        write_u32(c, m, out, secs as u32);
    }
    write(c, m, date, &tm_of(secs));
    c.r[0] = 0;
}

/// `sceKernelLibcGmtime_r(time_t *, struct tm *)` (also `Localtime_r`: the clock is UTC).
pub fn libc_gmtime_r(c: &mut Cpu, m: &mut GuestMemory) {
    let (t, out) = (c.r[0], c.r[1]);
    let secs = read_u32(c, m, t) as i32;
    write(c, m, out, &tm_of(i64::from(secs)));
    c.r[0] = out;
}

/// `sceKernelLibcClock()`: microseconds of the process.
pub fn libc_clock(c: &mut Cpu, _: &mut GuestMemory) {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    c.r[0] = START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_micros() as u32;
}

// ---- files ---------------------------------------------------------------------------------

/// `sceIoPwrite(fd, buf, size, offset)`: the 64-bit offset on the stack.
pub fn pwrite(c: &mut Cpu, m: &mut GuestMemory) {
    let offset = u64::from(arg(c, m, 4)) | (u64::from(arg(c, m, 5)) << 32);
    c.r[0] = (platform().file_pwrite)(m, c.r[0], c.r[1], c.r[2], offset);
}

pub fn mkdir(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().path_op)(m, crate::kernel::PathOp::Mkdir, c.r[0], 0);
}

pub fn rmdir(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().path_op)(m, crate::kernel::PathOp::Rmdir, c.r[0], 0);
}

pub fn remove(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().path_op)(m, crate::kernel::PathOp::Remove, c.r[0], 0);
}

pub fn rename(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().path_op)(m, crate::kernel::PathOp::Rename, c.r[0], c.r[1]);
}

/// `sceIoDevctl(dev, cmd, in, inlen, out, outlen)`: 0x3001 asks for a device's capacity
/// (`SceIoDevInfo`: max and free size as 64-bit, cluster size); the answer is a roomy card.
pub fn devctl(c: &mut Cpu, m: &mut GuestMemory) {
    let command = c.r[1];
    let out = arg(c, m, 4);
    let out_len = arg(c, m, 5);
    if command == 0x3001 && out != 0 && out_len >= 0x18 {
        let mut info = Vec::with_capacity(out_len as usize);
        info.extend_from_slice(&(16u64 << 30).to_le_bytes());
        info.extend_from_slice(&(8u64 << 30).to_le_bytes());
        info.extend_from_slice(&0x8000u32.to_le_bytes());
        info.resize(out_len.min(0x28) as usize, 0);
        write(c, m, out, &info);
    }
    c.r[0] = 0;
}

/// `sceFiosOverlayResolveWithRangeSync02(pid, flag, in, opt)`: no overlays are installed, so
/// the path resolves to itself, copied to `opt->out_path` up to `opt->max_path` bytes.
pub fn overlay_resolve(c: &mut Cpu, m: &mut GuestMemory) {
    let (input, opt) = (c.r[2], c.r[3]);
    let out = read_u32(c, m, opt);
    let max = read_u32(c, m, opt + 4);
    let mut path = cstr(c, m, input, max.max(1));
    path.truncate(max.saturating_sub(1) as usize);
    path.push(0);
    write(c, m, out, &path);
    c.r[0] = 0;
}

// ---- system dialogs ------------------------------------------------------------------------

/// Common-dialog kinds besides save data ([`crate::savedata::DIALOG_SAVE`]) and trophies.
pub const DIALOG_MSG: u32 = 1;
pub const DIALOG_IME: u32 = 3;
pub const DIALOG_NET_CHECK: u32 = 4;
pub const DIALOG_PHOTO: u32 = 5;

static CROSS_SAVE_HOOK: std::sync::OnceLock<fn() -> bool> = std::sync::OnceLock::new();
static NET_CHECK_OPENED_CUSTOM: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Register a handler invoked when the guest triggers the Cross-Save / NetCheck flow,
/// replacing PSN dialogs with the in-game Custom Songs menu.
pub fn set_cross_save_hook(f: fn() -> bool) {
    let _ = CROSS_SAVE_HOOK.set(f);
}

fn trigger_cross_save_hook() -> bool {
    CROSS_SAVE_HOOK.get().is_some_and(|hook| hook())
}

fn dialog_init(c: &mut Cpu, kind: u32) {
    if kind == DIALOG_NET_CHECK {
        let handled = trigger_cross_save_hook();
        NET_CHECK_OPENED_CUSTOM.store(handled, Ordering::Release);
    }
    c.r[0] = match DIALOG.compare_exchange(0, kind, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => 0,
        Err(_) => COMMON_DIALOG_ERROR_BUSY,
    };
}

fn dialog_status(c: &mut Cpu, kind: u32) {
    c.r[0] = if DIALOG.load(Ordering::Acquire) == kind {
        DIALOG_FINISHED
    } else {
        0
    };
}

fn dialog_term(c: &mut Cpu, kind: u32) {
    c.r[0] = match DIALOG.compare_exchange(kind, 0, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => 0,
        Err(_) => COMMON_DIALOG_ERROR_NOT_RUNNING,
    };
}

/// What the person chose: a message is answered yes / OK (result 0, button 1), the IME with
/// enter (result 0, 2), the others with result 0.
fn dialog_result(c: &mut Cpu, m: &mut GuestMemory, kind: u32) {
    let out = c.r[0];
    if DIALOG.load(Ordering::Acquire) != kind {
        c.r[0] = COMMON_DIALOG_ERROR_NOT_RUNNING;
        return;
    }
    if out != 0 {
        match kind {
            DIALOG_MSG => {
                write_u32(c, m, out + 4, 0);
                write_u32(c, m, out + 8, 1);
            }
            DIALOG_IME => {
                write_u32(c, m, out, 0);
                write_u32(c, m, out + 4, 2);
            }
            DIALOG_NET_CHECK => {
                let res = if NET_CHECK_OPENED_CUSTOM.swap(false, Ordering::AcqRel) {
                    1 // USER_CANCELED: dismisses guest PSN check cleanly while Custom Songs runs
                } else {
                    0
                };
                write_u32(c, m, out, res);
            }
            _ => write_u32(c, m, out, 0),
        }
    }
    c.r[0] = 0;
}

macro_rules! dialog {
    ($kind:expr, $init:ident, $status:ident, $result:ident, $term:ident) => {
        pub fn $init(c: &mut Cpu, _: &mut GuestMemory) {
            dialog_init(c, $kind)
        }
        pub fn $status(c: &mut Cpu, _: &mut GuestMemory) {
            dialog_status(c, $kind)
        }
        pub fn $result(c: &mut Cpu, m: &mut GuestMemory) {
            dialog_result(c, m, $kind)
        }
        pub fn $term(c: &mut Cpu, _: &mut GuestMemory) {
            dialog_term(c, $kind)
        }
    };
}

dialog!(DIALOG_MSG, msg_init, msg_status, msg_result, msg_term);
dialog!(DIALOG_IME, ime_init, ime_status, ime_result, ime_term);
dialog!(
    DIALOG_NET_CHECK,
    net_check_init,
    net_check_status,
    net_check_result,
    net_check_term
);
dialog!(
    DIALOG_PHOTO,
    photo_init,
    photo_status,
    photo_result,
    photo_term
);

// ---- network -------------------------------------------------------------------------------

/// `sceNetInit(SceNetInitParam *)`: memory, size, flags.
pub fn net_init(c: &mut Cpu, m: &mut GuestMemory) {
    let p = c.r[0];
    let ok = p != 0
        && m.read_u32(p).is_some_and(|x| x != 0)
        && m.read_u32(p + 4).is_some_and(|s| s >= 0x4000)
        && m.read_u32(p + 8) == Some(0);
    c.r[0] = if ok { 0 } else { 0x8041_0116 }; // SCE_NET_ERROR_EINVAL
}

/// `sceNetCtlInetGetState(int *)`: disconnected.
pub fn net_ctl_inet_state(c: &mut Cpu, m: &mut GuestMemory) {
    write_u32(c, m, c.r[0], 0);
    c.r[0] = 0;
}

// ---- what the game can no longer reach, or that has no counterpart here ---------------------

/// NP title-user storage (TUS/TSS), NGS voices and audio-out ports: online storage needs a
/// signed-in user (the game is told it is signed out), and sound goes through the native mixer
/// (`crate::sound`), not NGS. Native no-op: report success and let the caller move on, as the
/// other signed-out stubs in `crate::system` do. The first few hits are logged so a caller
/// that newly reaches one is visible.
pub fn unsupported(c: &mut Cpu, _: &mut GuestMemory) {
    static HITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16 {
        eprintln!(
            "[native] signed-out/NGS stub answered natively, caller 0x{:08x}",
            c.r[14] & !1
        );
    }
    c.r[0] = 0;
}

/// Online title-user storage (`sceNpTus*`) calls triggered from Cross-Save open Custom Songs cleanly.
pub fn tus_cross_save(c: &mut Cpu, m: &mut GuestMemory) {
    let _ = trigger_cross_save_hook();
    unsupported(c, m);
}

/// Compile-time replacement for Project DIVA X's Cross-Save sequence handlers
/// (`seqDownloadSavedata` / `seqUploadSavedata`), opening Custom Songs instead.
pub fn cross_save_seq_replace(c: &mut Cpu, m: &mut GuestMemory) {
    let this = c.r[0];
    if this != 0 {
        let state_ptr = read_u32(c, m, this.wrapping_add(0x64));
        if state_ptr != 0 {
            let cur = read_u32(c, m, state_ptr.wrapping_add(8));
            if cur != 0x14 {
                let _ = trigger_cross_save_hook();
                write_u32(c, m, state_ptr.wrapping_add(8), 0x14);
            }
        }
    }
    c.r[0] = 0;
}

/// Import stubs no code of the game refers to any more (their callers are native now): a call
/// would be a bug in this layer, so it is logged (throttled) and answered as a successful
/// no-op instead of stopping the guest thread.
pub fn unreachable(c: &mut Cpu, m: &mut GuestMemory) {
    unsupported(c, m)
}

/// The links bound here. Stubs the game cannot reach are listed in [`DEAD`].
pub static ENGINE: &[(u32, GuestFn)] = &[
    // libc: threads, process, time, files
    (0xb213_c11c, crate::kernel::g_81449320),
    (0xb213_c12c, zero), // sceKernelCallModuleExit
    (0xb213_c13c, crate::sync::delete_lw_mutex),
    (0xb213_c14c, zero), // sceIoChstat
    (0xb213_c15c, stack_chk_fail),
    (0xb213_c16c, crate::sync::signal_lw_cond),
    (0xb213_c1ac, crate::sync::delete_lw_cond),
    (0xb213_c1bc, exit_process),
    (0xb213_c1cc, snprintf),
    (0xb213_c1ec, crate::system::lseek),
    (0xb213_c1fc, crate::sync::try_lock_lw_mutex),
    (0xb213_c21c, crate::system::getstat),
    (0xb213_c22c, create_thread),
    (0xb213_c25c, wait_thread_end),
    (0xb213_c26c, crate::sync::wait_lw_cond),
    (0xb213_c27c, crate::sync::signal_lw_cond_all),
    (0xb213_c28c, start_thread),
    (0xb213_c29c, printf),
    (0xb213_c2ac, crate::system::write),
    (0xb213_c2bc, crate::system::read),
    (0xb213_c2cc, libc_time),
    (0xb213_c2ec, libc_gettimeofday),
    (0xb213_c2fc, libc_mktime),
    (0xb213_c30c, libc_gmtime_r),
    (0xb213_c31c, libc_clock),
    (0xb213_c32c, libc_gmtime_r),
    (0xb213_c35c, abort),
    (0xb213_c37c, crate::memory::find_link),
    (0xb213_c38c, crate::memory::free_link),
    (0xb213_c39c, crate::memory::base_link),
    (0xb213_c3ac, crate::memory::alloc_link),
    (0xb213_c3bc, delete_thread),
    (0xb213_c3cc, zero), // sceKernelUnregisterThreadEventHandler
    (0xb213_c3dc, crate::kernel::g_814495b0),
    (0xb213_c3ec, exit_thread),
    // libfios2
    (0xb222_3ae8, overlay_resolve),
    (0xb222_3af8, zero), // sceFiosOverlayAddForProcess02
    (0xb222_3b18, zero), // sceFiosOverlayGetInfoForProcess02
    (0xb222_3b28, zero), // sceFiosOverlayModifyForProcess02
    (0xb222_3b38, zero), // sceFiosOverlayRemoveForProcess02
    (0xb222_3b48, zero), // sceFiosOverlayGetRecommendedScheduler02
    (0xb222_3b58, assertion),
    (0xb222_3b68, crate::rtc::get_current_tick),
    (0xb222_3b78, crate::rtc::get_current_clock),
    (0xb222_3b88, crate::rtc::get_tick_resolution),
    (0xb222_3b98, crate::rtc::set_time64),
    (0xb222_3bb8, devctl),
    (0xb222_3bc8, crate::kernel::g_81449320),
    (0xb222_3bd8, crate::sync::delete_lw_mutex),
    (0xb222_3be8, zero), // sceIoChstat
    (0xb222_3bf8, stack_chk_fail),
    (0xb222_3c08, crate::sync::signal_lw_cond),
    (0xb222_3c18, crate::sync::lock_lw_mutex),
    (0xb222_3c48, zero), // sceIoIoctl
    (0xb222_3c78, crate::sync::delete_lw_cond),
    (0xb222_3c88, zero), // sceKernelGetThreadCpuAffinityMask2
    (0xb222_3c98, thread_info),
    (0xb222_3ca8, pwrite),
    (0xb222_3cb8, crate::sync::unlock_lw_mutex),
    (0xb222_3cc8, mkdir),
    (0xb222_3cd8, zero), // sceIoSync
    (0xb222_3ce8, crate::system::lseek),
    (0xb222_3cf8, crate::system::dread),
    (0xb222_3d08, crate::sync::try_lock_lw_mutex),
    (0xb222_3d18, crate::system::dopen),
    (0xb222_3d58, thread_priority),
    (0xb222_3d88, wait_thread_end),
    (0xb222_3d98, crate::sync::wait_lw_cond),
    (0xb222_3da8, remove),
    (0xb222_3db8, crate::sync::signal_lw_cond_all),
    (0xb222_3dc8, rmdir),
    (0xb222_3de8, rename),
    (0xb222_3df8, printf),
    (0xb222_3e08, zero), // sceIoSyncByFd
    (0xb222_3e18, crate::system::write),
    (0xb222_3e28, crate::system::dclose),
    (0xb222_3e48, crate::system::read),
    (0xb222_3e58, zero), // sceKernelChangeThreadCpuAffinityMask
    (0xb222_3e68, delete_thread),
    (0xb222_3e78, crate::kernel::g_814495b0),
    (0xb222_3e98, zero), // sceKernelChangeThreadPriority2
    (0xb222_3eb8, exit_thread),
    (0xb222_3ec8, system_time_wide),
    (0xb222_3ee8, zero), // __sce_aeabi_idiv0: the run-time handles division by zero
    (0xb222_3ef8, zero), // __sce_aeabi_ldiv0
    // the engine: process
    (0x8144_9350, load_start_module),
    (0x8144_9370, stack_chk_fail),
    (0x8144_94f0, printf),
    (0x8144_95a0, exit_thread),
    // dialogs
    (0x8144_7910, msg_init),
    (0x8144_78b0, msg_status),
    (0x8144_79e0, msg_result),
    (0x8144_7940, msg_term),
    (0x8144_7880, ime_init),
    (0x8144_7a10, ime_status),
    (0x8144_78a0, ime_result),
    (0x8144_7950, ime_term),
    (0x8144_78d0, zero), // sceImeDialogAbort
    (0x8144_7990, net_check_init),
    (0x8144_7930, net_check_status),
    (0x8144_79b0, net_check_result),
    (0x8144_7960, net_check_term),
    (0x8144_7900, photo_init),
    (0x8144_7860, photo_status),
    (0x8144_7a20, photo_result),
    (0x8144_7920, photo_term),
    // photos: JPEG and export
    (0x8144_7b20, crate::jpeg::decode_ycbcr),
    (0x8144_7b30, crate::jpeg::get_output_info),
    (0x8144_7b40, crate::jpeg::accept),
    (0x8144_7b50, crate::jpeg::csc_basic),
    (0x8144_7b60, crate::jpeg::accept),
    (0x8144_7b70, crate::jpeg::csc_mjpeg),
    (0x8144_7b80, crate::jpeg::enc_context_size),
    (0x8144_7b90, crate::jpeg::enc_init_with_param),
    (0x8144_7ba0, crate::jpeg::enc_set_header_mode),
    (0x8144_7bb0, crate::jpeg::enc_csc),
    (0x8144_7bc0, crate::jpeg::enc_set_compression_ratio),
    (0x8144_7bd0, crate::jpeg::enc_encode),
    (0x8144_7be0, crate::jpeg::accept),
    (0x8144_7c00, crate::jpeg::photo_export_from_data),
    (0x8144_7bf0, zero), // sceShutterSoundPlay
    // camera: none attached, so it never delivers a picture
    (0x8144_7c20, zero),
    (0x8144_7c30, zero),
    (0x8144_7c40, zero),
    (0x8144_7c50, zero),
    (0x8144_7c60, zero),
    (0x8144_7c70, zero),
    (0x8144_7c80, zero),
    (0x8144_7c90, zero),
    (0x8144_7ca0, zero),
    (0x8144_7cb0, zero),
    (0x8144_7cc0, zero),
    // motion sensors: the console at rest, the game's buffers stay as it left them
    (0x8144_7cf0, zero),
    (0x8144_7d00, zero),
    (0x8144_7d10, zero),
    // network: initialised, never connected
    (0x8144_7d20, zero), // sceNetCtlInit
    (0x8144_7d30, net_ctl_inet_state),
    (0x8144_7d40, zero), // sceNetCtlTerm
    (0x8144_7d50, zero), // sceNetCtlCheckCallback
    (0x8144_7d60, zero), // sceNetTerm
    (0x8144_7d70, net_init),
    (0x8144_7ff0, zero), // sceSslTerm
    (0x8144_8000, zero), // sceSslInit
    (0x8144_8010, zero), // sceHttpInit
    (0x8144_8020, zero), // sceHttpTerm
    // audio decoding
    (0x8144_8160, crate::audiodec::create_decoder),
    (0x8144_8170, crate::audiodec::decode),
    (0x8144_8180, crate::audiodec::delete_decoder),
    // GXM that the engine still calls directly
    (0x8144_8350, zero), // sceGxmFinish: the renderer finishes each scene itself
    (0x8144_83a0, zero), // sceGxmSetFrontVisibilityTestIndex: no visibility queries
    (0x8144_8440, zero), // sceGxmSetFrontVisibilityTestEnable
    (0x8144_8690, zero), // sceGxmSetFrontVisibilityTestOp
    (0x8144_85c0, crate::setup::release_program),
    (0x8144_8660, crate::setup::release_program),
    (0x8144_8740, crate::setup::unregister_program),
    (0x8144_8630, crate::setup::display_finish),
    // BGM port acquisition called from SoundSystem::init (`0x8138dc80`)
    (0x8144_89f0, zero), // sceAppMgrAcquireBgmPort
    (0x8144_8a00, zero), // sceAppMgrReleaseBgmPort
    // Cross-Save sequence menus replaced at compile time with Custom Songs
    (0x8113_cf26, cross_save_seq_replace),
    (0x8113_f95e, cross_save_seq_replace),
    // online storage (Cross-Save -> Custom Songs) and NGS/audio-out ports
    (0x8144_7e30, tus_cross_save),
    (0x8144_7e40, tus_cross_save),
    (0x8144_7e80, tus_cross_save),
    (0x8144_7ea0, tus_cross_save),
    (0x8144_7ec0, tus_cross_save),
    (0x8144_7ed0, tus_cross_save),
    (0x8144_7ee0, tus_cross_save),
    (0x8144_7ef0, tus_cross_save),
    (0x8144_7f30, tus_cross_save),
    (0x8144_7f40, tus_cross_save),
    (0x8144_7f50, tus_cross_save),
    (0x8144_7f60, tus_cross_save),
    (0x8144_7f80, tus_cross_save),
    (0x8144_7fa0, tus_cross_save),
    (0x8144_81a0, unsupported),
    (0x8144_81c0, unsupported),
    (0x8144_81f0, unsupported),
    (0x8144_8250, unsupported),
    (0x8144_8260, unsupported),
    (0x8144_82e0, unsupported),
];

/// Import stubs of the eboot that no recompiled code refers to: every caller is native now
/// (measured over the generated program, 4 December 2026). Bound so that a call cannot fall
/// through to anything else.
pub static DEAD: &[(u32, GuestFn)] = &[
    (0x8144_7550, unreachable), // sceDisplayGetRefreshRate
    (0x8144_7970, unreachable), // sceCommonDialogUpdate
    (0x8144_7cd0, unreachable), // sceMotionReset
    (0x8144_7ce0, unreachable), // sceMotionStartSampling
    (0x8144_7e20, unreachable), // sceNpTusDeleteMultiSlotVariable
    (0x8144_7e50, unreachable), // sceNpTusAddAndGetVariable
    (0x8144_7e60, unreachable), // sceNpTusDeleteMultiSlotDataVUser
    (0x8144_7e70, unreachable), // sceNpTusDeleteMultiSlotVariableVUser
    (0x8144_7e90, unreachable), // sceNpTusGetMultiSlotVariable
    (0x8144_7eb0, unreachable), // sceNpTusTryAndSetVariableVUser
    (0x8144_7f00, unreachable), // sceNpTusSetMultiSlotVariableVUser
    (0x8144_7f10, unreachable), // sceNpTusSetMultiSlotVariable
    (0x8144_7f20, unreachable), // sceNpTusTryAndSetVariable
    (0x8144_7f70, unreachable), // sceNpTssGetData
    (0x8144_7f90, unreachable), // sceNpTusAddAndGetVariableVUser
    (0x8144_7fb0, unreachable), // sceNpTusDeleteMultiSlotData
    (0x8144_7fc0, unreachable), // sceNpTusGetMultiSlotVariableVUser
    (0x8144_80e0, unreachable), // sceAppMgrReceiveSystemEvent
    (0x8144_80f0, unreachable), // _sceAppMgrGetAppState
    (0x8144_8190, unreachable), // sceNgsRackInit
    (0x8144_81b0, unreachable), // sceNgsVoiceSetModuleCallback
    (0x8144_81d0, unreachable), // sceNgsRackGetRequiredMemorySize
    (0x8144_81e0, unreachable), // sceNgsSystemRelease
    (0x8144_8200, unreachable), // sceNgsSystemUpdate
    (0x8144_8210, unreachable), // sceNgsSystemGetRequiredMemorySize
    (0x8144_8220, unreachable), // sceNgsVoiceDefGetMasterBuss
    (0x8144_8230, unreachable), // sceNgsPatchGetInfo
    (0x8144_8240, unreachable), // sceNgsVoicePatchSetVolumesMatrix
    (0x8144_8270, unreachable), // sceNgsPatchRemoveRouting
    (0x8144_8280, unreachable), // sceNgsPatchCreateRouting
    (0x8144_8290, unreachable), // sceNgsRackRelease
    (0x8144_82a0, unreachable), // sceNgsVoiceDefGetTemplate1
    (0x8144_82b0, unreachable), // sceNgsSystemInit
    (0x8144_82c0, unreachable), // sceNgsVoicePlay
    (0x8144_82d0, unreachable), // sceNgsRackGetVoiceHandle
    (0x8144_82f0, unreachable), // sceAudioOutOpenPort
    (0x8144_8300, unreachable), // sceAudioOutSetVolume
    (0x8144_8310, unreachable), // sceAudioOutReleasePort
    (0x8144_8340, unreachable), // sceGxmProgramGetParameter
    (0x8144_8390, unreachable), // sceGxmTextureInitCube
    (0x8144_83d0, unreachable), // sceGxmSetFrontDepthFunc
    (0x8144_83e0, unreachable), // sceGxmProgramParameterGetCategory
    (0x8144_8410, unreachable), // sceGxmProgramFindParameterByName
    (0x8144_8420, unreachable), // sceGxmSetFragmentTexture
    (0x8144_8430, unreachable), // sceGxmShaderPatcherRegisterProgram
    (0x8144_8450, unreachable), // sceGxmSetVertexProgram
    (0x8144_8460, unreachable), // sceGxmPadHeartbeat
    (0x8144_8470, unreachable), // sceGxmSetViewport
    (0x8144_84a0, unreachable), // sceGxmTextureInitLinear
    (0x8144_84c0, unreachable), // sceGxmShaderPatcherAddRefFragmentProgram
    (0x8144_84d0, unreachable), // sceGxmShaderPatcherCreateFragmentProgram
    (0x8144_84e0, unreachable), // sceGxmProgramParameterGetResourceIndex
    (0x8144_84f0, unreachable), // sceGxmSetUniformDataF
    (0x8144_8500, unreachable), // sceGxmTextureInitLinearStrided
    (0x8144_8520, unreachable), // sceGxmSetRegionClip
    (0x8144_8540, unreachable), // sceGxmReserveFragmentDefaultUniformBuffer
    (0x8144_8550, unreachable), // sceGxmProgramParameterGetType
    (0x8144_8570, unreachable), // sceGxmBeginScene
    (0x8144_8590, unreachable), // sceGxmSetVertexStream
    (0x8144_85a0, unreachable), // sceGxmReserveVertexDefaultUniformBuffer
    (0x8144_85b0, unreachable), // sceGxmShaderPatcherGetProgramFromId
    (0x8144_85d0, unreachable), // sceGxmSetFragmentProgram
    (0x8144_8620, unreachable), // sceGxmShaderPatcherCreateVertexProgram
    (0x8144_8640, unreachable), // sceGxmDraw
    (0x8144_8650, unreachable), // sceGxmProgramParameterGetComponentCount
    (0x8144_8670, unreachable), // sceGxmSetBackDepthWriteEnable
    (0x8144_86a0, unreachable), // sceGxmTextureInitSwizzled
    (0x8144_86b0, unreachable), // sceGxmProgramGetParameterCount
    (0x8144_86c0, unreachable), // sceGxmProgramParameterGetArraySize
    (0x8144_86d0, unreachable), // sceGxmSetCullMode
    (0x8144_86e0, unreachable), // sceGxmTextureInitTiled
    (0x8144_8710, unreachable), // sceGxmDisplayQueueAddEntry
    (0x8144_8750, unreachable), // sceGxmSetFrontDepthWriteEnable
    (0x8144_8780, unreachable), // sceGxmSetFrontPolygonMode
    (0x8144_8790, unreachable), // sceGxmEndScene
    (0x8144_87a0, unreachable), // sceDisplaySetFrameBuf
    (0x8144_87b0, unreachable), // sceDisplayWaitVblankStartMulti
    (0x8144_9390, unreachable), // __sce_aeabi_idiv0
    (0x8144_94d0, unreachable), // sceKernelSignalLwCondAll
    (0x8144_9500, unreachable), // __sce_aeabi_ldiv0
];

/// `SceNgs`/`SceAudio` imports, bound only in direct-PCM mode (`crate::direct_pcm`): the guest
/// engine then runs its own sound system (its sound thread drives `sceNgsSystemUpdate`, module
/// callbacks refill the streams) and the final mixed PCM handed to `sceAudioOutOutput` goes
/// straight to the host device (`divax_sound::ngs`). In mixer mode the same stubs stay answered by
/// the dead/unsupported entries above. Stub addresses are the eboot's own import table.
pub static NGS: &[(u32, GuestFn)] = &[
    (0x8144_8190, divax_sound::ngs::rack_init), // sceNgsRackInit
    (0x8144_81a0, divax_sound::ngs::voice_kill), // sceNgsVoiceKill
    (0x8144_81b0, divax_sound::ngs::voice_set_module_callback), // sceNgsVoiceSetModuleCallback
    (0x8144_81c0, divax_sound::ngs::voice_unlock_params), // sceNgsVoiceUnlockParams
    (0x8144_81d0, divax_sound::ngs::rack_get_required_mem), // sceNgsRackGetRequiredMemorySize
    (0x8144_81e0, divax_sound::ngs::system_release), // sceNgsSystemRelease
    (0x8144_81f0, divax_sound::ngs::voice_get_info), // sceNgsVoiceGetInfo
    (0x8144_8200, divax_sound::ngs::system_update), // sceNgsSystemUpdate
    (0x8144_8210, divax_sound::ngs::system_get_required_mem), // sceNgsSystemGetRequiredMemorySize
    (0x8144_8220, divax_sound::ngs::voice_def_master_buss), // sceNgsVoiceDefGetMasterBuss
    (0x8144_8230, divax_sound::ngs::patch_get_info), // sceNgsPatchGetInfo
    (0x8144_8240, divax_sound::ngs::patch_set_volume_matrix), // sceNgsVoicePatchSetVolumesMatrix
    (0x8144_8250, divax_sound::ngs::voice_lock_params), // sceNgsVoiceLockParams
    (0x8144_8260, divax_sound::ngs::voice_get_state_data), // sceNgsVoiceGetStateData
    (0x8144_8270, divax_sound::ngs::patch_remove_routing), // sceNgsPatchRemoveRouting
    (0x8144_8280, divax_sound::ngs::patch_create_routing), // sceNgsPatchCreateRouting
    (0x8144_8290, divax_sound::ngs::rack_release), // sceNgsRackRelease
    (0x8144_82a0, divax_sound::ngs::voice_def_template1), // sceNgsVoiceDefGetTemplate1
    (0x8144_82b0, divax_sound::ngs::system_init), // sceNgsSystemInit
    (0x8144_82c0, divax_sound::ngs::voice_play), // sceNgsVoicePlay
    (0x8144_82d0, divax_sound::ngs::rack_get_voice_handle), // sceNgsRackGetVoiceHandle
    (0x8144_82e0, divax_sound::ngs::audio_out_output), // sceAudioOutOutput
    (0x8144_82f0, divax_sound::ngs::audio_out_open_port), // sceAudioOutOpenPort
    (0x8144_8300, divax_sound::ngs::audio_out_set_volume), // sceAudioOutSetVolume
    (0x8144_8310, divax_sound::ngs::audio_out_release_port), // sceAudioOutReleasePort
];

/// Whether `address` is one of the direct-PCM NGS/audio-out stubs above (the table is sorted).
pub fn in_ngs(address: u32) -> bool {
    NGS.binary_search_by_key(&address, |(a, _)| *a).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tm_of_a_known_instant() {
        // 2026-12-02 01:02:03 UTC, a Wednesday, day 335 of the year.
        let tm = tm_of(1_796_173_323);
        let f =
            |i: usize| i32::from_le_bytes([tm[4 * i], tm[4 * i + 1], tm[4 * i + 2], tm[4 * i + 3]]);
        assert_eq!(
            (f(0), f(1), f(2), f(3), f(4), f(5), f(6), f(7)),
            (3, 2, 1, 2, 11, 126, 3, 335)
        );
    }
}
