//! The loaded modules as the kernel knows them: `sceKernelGetModuleInfoByAddr` (what C++
//! exception unwinding asks to find a module's exception tables), `sceKernelGetProcessParam`, and
//! the process-level calls libc makes (time, standard streams, exit).

use crate::hle::{cstr, write, write_u32};
use divax_rt::exec::{self, Stop};
use divax_rt::{Cpu, GuestMemory};
use std::sync::{Mutex, OnceLock};

/// One loaded module, at its placed addresses.
#[derive(Debug, Clone, Default)]
pub struct Record {
    pub uid: u32,
    pub name: String,
    pub attribute: u16,
    pub version: u16,
    pub start: u32,
    pub stop: u32,
    pub exidx: (u32, u32),
    pub extab: (u32, u32),
    pub tls: (u32, u32, u32),
    /// (address, memsz, filesz, permissions) per loadable segment.
    pub segments: Vec<(u32, u32, u32, u32)>,
}

fn records() -> std::sync::MutexGuard<'static, Vec<Record>> {
    static RECORDS: OnceLock<Mutex<Vec<Record>>> = OnceLock::new();
    RECORDS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub fn register(record: Record) {
    records().push(record);
}

/// Bundled module files already loaded: file stem (`libfios2`) → module name.
fn files() -> std::sync::MutexGuard<'static, Vec<(String, String)>> {
    static FILES: OnceLock<Mutex<Vec<(String, String)>>> = OnceLock::new();
    FILES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub fn register_file(stem: &str, module: &str) {
    files().push((stem.to_string(), module.to_string()));
}

/// `SceUID sceKernelLoadStartModule(const char *path, SceSize args, const void *argp, int flags,
/// const SceKernelLMOption *opt, int *status)`: the bundled modules are loaded and started at
/// boot, so loading one again gives its UID (and a started status); anything else is not found.
pub fn load_start_module(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let path = cpu.r[0];
    let status = crate::hle::arg(cpu, mem, 5);
    let path = String::from_utf8_lossy(&cstr(cpu, mem, path, 256)).into_owned();
    let stem = path
        .rsplit(['/', ':'])
        .next()
        .unwrap_or("")
        .trim_end_matches(".suprx")
        .to_string();
    let module = files()
        .iter()
        .find(|(s, _)| s.eq_ignore_ascii_case(&stem))
        .map(|(_, m)| m.clone());
    let uid = module.and_then(|m| records().iter().find(|r| r.name == m).map(|r| r.uid));
    eprintln!("[modules] sceKernelLoadStartModule({path}) = {uid:x?}");
    cpu.r[0] = match uid {
        Some(uid) => {
            if status != 0 {
                write_u32(cpu, mem, status, 0);
            }
            uid
        }
        None => 0x8002_D082, // SCE_KERNEL_ERROR_MODULEMGR_NOENT
    };
}

static PROCESS_PARAM: OnceLock<u32> = OnceLock::new();

pub fn set_process_param(address: u32) {
    let _ = PROCESS_PARAM.set(address);
}

/// `SceProcessParam *sceKernelGetProcessParam(void)`: the program's `sce_process_param`.
pub fn get_process_param(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = PROCESS_PARAM.get().copied().unwrap_or(0);
}

/// `int sceKernelGetModuleInfoByAddr(const void *addr, SceKernelModuleInfo *info)`: the
/// 0x1B8-byte info of the module whose segments hold `addr`.
pub fn get_module_info_by_addr(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (addr, out) = (cpu.r[0], cpu.r[1]);
    let found = records()
        .iter()
        .find(|r| {
            r.segments
                .iter()
                .any(|(base, size, ..)| (*base..base.wrapping_add(*size)).contains(&addr))
        })
        .cloned();
    let Some(r) = found else {
        cpu.r[0] = 0x8002_D082; // SCE_KERNEL_ERROR_MODULEMGR_NOENT
        return;
    };
    let mut info = vec![0u8; 0x1B8];
    let mut put = |at: usize, v: u32| info[at..at + 4].copy_from_slice(&v.to_le_bytes());
    put(0x00, 0x1B8);
    put(0x04, r.uid);
    put(0x08, u32::from(r.attribute) | (u32::from(r.version) << 16));
    put(0x28, 0);
    put(0x2C, r.start);
    put(0x30, r.stop);
    put(0x34, 0);
    put(0x38, r.exidx.0);
    put(0x3C, r.exidx.1);
    put(0x40, r.extab.0);
    put(0x44, r.extab.1);
    put(0x48, r.tls.0);
    put(0x4C, r.tls.1);
    put(0x50, r.tls.2);
    // path[256] at 0x54, then four 0x18-byte segment infos at 0x154, then the state at 0x1B4.
    for (i, (base, memsz, filesz, perms)) in r.segments.iter().take(4).enumerate() {
        let at = 0x154 + 0x18 * i;
        put(at, 0x18);
        put(at + 4, *perms);
        put(at + 8, *base);
        put(at + 12, *memsz);
        put(at + 16, *filesz);
    }
    put(0x1B4, 6); // SCE_KERNEL_MODULE_STATE_STARTED
    let name = r.name.as_bytes();
    let n = name.len().min(27);
    info[0x0C..0x0C + n].copy_from_slice(&name[..n]);
    let path = format!("app0:sce_module/{}.suprx", r.name);
    let p = path.as_bytes();
    info[0x54..0x54 + p.len().min(255)].copy_from_slice(&p[..p.len().min(255)]);
    write(cpu, mem, out, &info);
    cpu.r[0] = 0;
}

// ---- time --------------------------------------------------------------------------------

fn unix_secs() -> u64 {
    crate::rtc::unix_micros() / 1_000_000
}

/// `time_t sceKernelLibcTime(time_t *t)`: 32-bit seconds since 1970.
pub fn libc_time(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let out = cpu.r[0];
    let secs = unix_secs() as u32;
    if out != 0 {
        write_u32(cpu, mem, out, secs);
    }
    cpu.r[0] = secs;
}

/// `int sceKernelLibcGettimeofday(struct timeval *tv, struct timezone *tz)`: UTC, no offset.
pub fn libc_gettimeofday(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (tv, tz) = (cpu.r[0], cpu.r[1]);
    let micros = crate::rtc::unix_micros();
    if tv != 0 {
        write_u32(cpu, mem, tv, (micros / 1_000_000) as u32);
        write_u32(cpu, mem, tv + 4, (micros % 1_000_000) as u32);
    }
    if tz != 0 {
        write(cpu, mem, tz, &[0u8; 8]);
    }
    cpu.r[0] = 0;
}

/// `clock_t sceKernelLibcClock(void)`: microseconds of process time.
pub fn libc_clock(cpu: &mut Cpu, _: &mut GuestMemory) {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    cpu.r[0] = START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_micros() as u32;
}

/// A `struct tm` (nine ints: sec, min, hour, mday, mon, year-1900, wday, yday, isdst) for
/// `secs` since 1970, UTC.
fn tm_of(secs: i64) -> [u8; 36] {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let date =
        crate::rtc::date_time(crate::rtc::UNIX_EPOCH_TICKS.wrapping_add_signed(secs * 1_000_000));
    let h = |i: usize| i32::from(u16::from_le_bytes([date[i], date[i + 1]]));
    let (year, month, day) = (h(0), h(2), h(4));
    let jan1 = crate::rtc::tick(&{
        let mut d = [0u8; 16];
        d[0..2].copy_from_slice(&(year as u16).to_le_bytes());
        d[2..4].copy_from_slice(&1u16.to_le_bytes());
        d[4..6].copy_from_slice(&1u16.to_le_bytes());
        d
    });
    let yday = ((crate::rtc::UNIX_EPOCH_TICKS as i64 + days * 86_400_000_000 - jan1 as i64)
        / 86_400_000_000) as i32;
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
    for (i, v) in fields.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

/// `struct tm *sceKernelLibc{Gmtime,Localtime}_r(const time_t *t, struct tm *out)`: the console's
/// zone is UTC.
pub fn libc_gmtime_r(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (t, out) = (cpu.r[0], cpu.r[1]);
    let secs = mem.read_u32(t).unwrap_or(0) as i32;
    let tm = tm_of(i64::from(secs));
    write(cpu, mem, out, &tm);
    cpu.r[0] = out;
}

/// `int sceKernelLibcMktime(struct tm *date, time_t *out, ...)`: normalises nothing, converts.
pub fn libc_mktime(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (date, out) = (cpu.r[0], cpu.r[1]);
    if date == 0 {
        cpu.r[0] = 0x8002_0003; // SCE_KERNEL_ERROR_INVALID_ARGUMENT
        return;
    }
    let f = |i: u32| mem.read_u32(date + 4 * i).unwrap_or(0) as i32;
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
        write_u32(cpu, mem, out, secs as u32);
    }
    let tm = tm_of(secs);
    write(cpu, mem, date, &tm);
    cpu.r[0] = 0;
}

// ---- standard streams and process exit -------------------------------------------------------

pub const STDIN: u32 = 0x0F00_0000;
pub const STDOUT: u32 = 0x0F00_0002;
pub const STDERR: u32 = 0x0F00_0004;

pub fn get_stdin(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = STDIN;
}

pub fn get_stdout(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = STDOUT;
}

pub fn get_stderr(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = STDERR;
}

/// `int sceKernelExitProcess(int status)`.
pub fn exit_process(cpu: &mut Cpu, _: &mut GuestMemory) {
    exec::stop(Stop::Exit { code: cpu.r[0] })
}

/// `sceKernelCallAbortHandler()`: abort.
pub fn call_abort_handler(_: &mut Cpu, _: &mut GuestMemory) {
    exec::stop(Stop::Exit { code: 0x8000_0000 })
}

/// `int sceClibPrintf(const char *format, ...)`: the format string as is (arguments are not
/// substituted; it is diagnostic output).
pub fn clib_printf(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let format = cpu.r[0];
    let text = String::from_utf8_lossy(&cstr(cpu, mem, format, 1024)).into_owned();
    eprint!("[guest] {text}");
    cpu.r[0] = text.len() as u32;
}

/// `int sceClibSnprintf(char *out, size_t n, const char *format, ...)`: the format string,
/// truncated (no substitution).
pub fn clib_snprintf(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (out, n, format) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let mut text = cstr(cpu, mem, format, 1024);
    let len = text.len() as u32;
    if n > 0 {
        text.truncate(n as usize - 1);
        text.push(0);
        write(cpu, mem, out, &text);
    }
    cpu.r[0] = len;
}

/// `SceUID sceKernelRegisterThreadEventHandler(...)`: accepted; thread events are not raised.
pub fn register_thread_event_handler(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = 0x0050_0001;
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
