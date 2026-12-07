//! The loaded modules as the kernel knows them: `sceKernelGetModuleInfoByAddr` (what C++
//! exception unwinding asks to find a module's exception tables), `sceKernelGetProcessParam`, and
//! the process-level calls libc makes (time, standard streams, exit).

use divax_rt::GuestMemory;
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

pub(crate) fn register(record: Record) {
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

pub(crate) fn register_file(stem: &str, module: &str) {
    files().push((stem.to_string(), module.to_string()));
}

/// The uid of the loaded module the guest path at `path` names (every module is loaded at
/// boot), with 0 to `status`; or `SCE_KERNEL_ERROR_MODULEMGR_NOENT`.
pub(crate) fn load_module(mem: &mut GuestMemory, path: u32, status: u32) -> u32 {
    let bytes: Vec<u8> = (0..256)
        .map_while(|i| mem.read_u8(path.wrapping_add(i)).filter(|&b| b != 0))
        .collect();
    let path = String::from_utf8_lossy(&bytes).into_owned();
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
    match uid {
        Some(uid) => {
            if status != 0 {
                let _ = mem.write_u32(status, 0);
            }
            uid
        }
        None => 0x8002_D082, // SCE_KERNEL_ERROR_MODULEMGR_NOENT
    }
}

static PROCESS_PARAM: OnceLock<u32> = OnceLock::new();

pub(crate) fn set_process_param(address: u32) {
    let _ = PROCESS_PARAM.set(address);
}

/// The program's `SceProcessParam` (0 before it is loaded).
pub(crate) fn process_param() -> u32 {
    PROCESS_PARAM.get().copied().unwrap_or(0)
}

/// `SceKernelModuleInfo` of the module holding `addr` to `out`: 0, or an error code.
pub(crate) fn module_info(mem: &mut GuestMemory, addr: u32, out: u32) -> u32 {
    let found = records()
        .iter()
        .find(|r| {
            r.segments
                .iter()
                .any(|(base, size, ..)| (*base..base.wrapping_add(*size)).contains(&addr))
        })
        .cloned();
    let Some(r) = found else {
        return 0x8002_D082; // SCE_KERNEL_ERROR_MODULEMGR_NOENT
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
    match mem.write_bytes(out, &info) {
        Some(()) => 0,
        None => 0x8002_0006, // SCE_KERNEL_ERROR_ILLEGAL_ADDR
    }
}

// ---- time --------------------------------------------------------------------------------

// ---- standard streams and process exit -------------------------------------------------------

pub(crate) const STDOUT: u32 = divax_native::system::STDOUT;
pub(crate) const STDERR: u32 = divax_native::system::STDERR;
