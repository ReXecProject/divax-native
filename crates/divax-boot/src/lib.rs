//! Booting a recompiled module: what the Vita's loader and kernel do before the first instruction.
//!
//! 1. Map the module's loadable segments into guest memory at their linked addresses. The game is
//!    an `ET_SCE_RELEXEC` module, but its relocations are already resolved for those addresses
//!    (`divaxctl reloc` checks this), so placing it there needs no patching.
//! 2. Bind every import stub to its NID; a stub neither linked to a bundled module nor bound to
//!    native code stops the run when called.
//! 3. Give the main thread a stack and call `module_start(0, NULL)`, as the kernel does.
//!
//! A run ends when `module_start` returns or the guest thread stops; the [`Stop`] says why.

use divax_loader::{Elf32, ModuleInfo, NidMap};
use divax_rt::exec::{self, GuestFn, Program, Stop};
use divax_rt::{Cpu, GuestMemory};
use std::path::{Path, PathBuf};

pub mod apputil;
pub use divax_native::audiodec as audio;
mod avc_order;
pub mod capture;
pub mod devices;
pub mod gxm;
pub mod heap;
pub mod interp;
pub mod io;
pub mod runtime;
pub use divax_native::jpeg;
pub mod kernel;
pub mod modules;
mod prefetch;
/// What the frame pacer needs from the operating system: `platform/macos.rs`,
/// `platform/linux.rs` and `platform/windows.rs`.
#[cfg_attr(target_os = "macos", path = "platform/macos.rs")]
#[cfg_attr(any(target_os = "linux", target_os = "android"), path = "platform/linux.rs")]
#[cfg_attr(windows, path = "platform/windows.rs")]
mod platform;
pub use divax_native::rtc;
pub use divax_native::ult;
pub use platform::pin_to;
pub mod video;

/// The whole 32-bit guest address space.
const GUEST_SPACE: usize = 1 << 32;
/// The main thread's stack: 1 MiB ending at the bundled modules' base
/// (`MODULE_BASE`), far above the memblock range and the module's segments —
/// the space below it is the guest pools' budget (`divax_native::memory`).
pub const STACK_TOP: u32 = 0xE000_0000;
pub const STACK_SIZE: u32 = 1 << 20;

/// How a boot went.
#[derive(Debug)]
pub enum Outcome {
    /// `module_start` returned this value in r0.
    Returned(u32),
    Stopped(Stop),
}

/// Where the game's files are, and which of its bundled modules run as guest code.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// The decrypted application tree, mounted as `app0:`.
    pub app0: Option<PathBuf>,
    /// A folder with the decrypted ELFs of the modules in `app0:sce_module` (`libfios2.elf`, ...).
    pub modules: Option<PathBuf>,
    /// The writable memory card, mounted as `ux0:`.
    pub ux0: Option<PathBuf>,
    /// The game's save data, mounted as `savedata0:`; without it, `ux0:user/00/savedata/<app>`.
    pub saves: Option<PathBuf>,
}

impl Config {
    /// `DIVAX_APP0` and `DIVAX_MODULES`.
    pub fn from_env() -> Self {
        Self {
            app0: std::env::var_os("DIVAX_APP0").map(PathBuf::from),
            modules: std::env::var_os("DIVAX_MODULES").map(PathBuf::from),
            ux0: std::env::var_os("DIVAX_UX0").map(PathBuf::from),
            saves: std::env::var_os("DIVAX_SAVES").map(PathBuf::from),
        }
    }
}

/// The bundled modules that run as guest code (LLE), as Vita3K runs them by default, in the
/// order they start. The others (libult, ...) are implemented on the host.
pub const LLE_MODULES: &[&str] = &["libc", "libfios2"];
/// Where bundled modules are placed: every Vita module links at 0x8100_0000, so all but the game
/// move, above the main thread's stack.
const MODULE_BASE: u32 = 0xE000_0000;

/// A module placed in guest memory.
struct Loaded {
    info: ModuleInfo,
    /// How far above its linked addresses it was placed.
    shift: u32,
    /// Its code: the text segment up to the import stubs.
    code: (u32, u32),
    /// (stub, library, NID, name) per imported function, at the placed addresses.
    imports: Vec<(u32, String, u32, String)>,
    /// Where each segment went, for binding variable imports.
    placements: Vec<divax_loader::reloc::Placement>,
    /// (library, NID, reference relocations) per imported variable.
    variables: Vec<(String, u32, Vec<u8>)>,
}

/// Guest memory as a relocation target.
struct Patch<'a>(&'a mut GuestMemory);

impl divax_loader::reloc::Patchable for Patch<'_> {
    fn read_u32(&self, address: u32) -> Option<u32> {
        self.0.read_u32(address)
    }
    fn write_u32(&mut self, address: u32, value: u32) -> Option<()> {
        self.0.write_u32(address, value)
    }
    fn write_u8(&mut self, address: u32, value: u8) -> Option<()> {
        self.0.write_u8(address, value)
    }
}

impl Loaded {
    fn entry(&self, nid: u32) -> Option<u32> {
        self.info
            .exports
            .iter()
            .find(|e| e.library.is_none() && e.nid == nid)
            .map(|e| e.address.wrapping_add(self.shift))
    }
}

/// Place a module `shift` bytes above its linked addresses: copy its segments, apply its
/// relocations for that placement, and read its tables.
fn place(elf: &Elf32, shift: u32, mem: &mut GuestMemory, names: &NidMap) -> Result<Loaded, String> {
    use divax_loader::reloc;
    let info = ModuleInfo::read(elf).map_err(|e| format!("module info: {e}"))?;
    let mut image = reloc::Image::from_elf_shifted(elf, shift);
    let mut placements = reloc::preferred_placements(elf);
    for p in &mut placements {
        p.load = p.load.wrapping_add(shift);
    }
    if shift != 0 {
        for stream in reloc::streams(elf) {
            reloc::apply(stream, &placements, &mut image)
                .map_err(|e| format!("{}: relocation: {e}", info.name))?;
        }
    }
    for (base, bytes) in &image.segments {
        mem.write_bytes(*base, bytes)
            .ok_or_else(|| format!("segment 0x{base:08x} does not fit in memory"))?;
    }
    let imports: Vec<(u32, String, u32, String)> = info
        .import_stubs()
        .map(|(library, nid, stub)| {
            let name = names
                .name(library, nid)
                .map(str::to_string)
                .unwrap_or_else(|| format!("{library}_{nid:08X}"));
            (
                (stub & !1).wrapping_add(shift),
                library.to_string(),
                nid,
                name,
            )
        })
        .collect();
    // A variable's reference table: a header word whose bits 4..28 are the table's size in bytes,
    // header included, then the relocation entries.
    let mut variables = Vec::new();
    for library in &info.imports {
        for (nid, entry) in library.variables.iter().zip(&library.variable_entries) {
            let Some(header) = elf.read(*entry, 4) else {
                continue;
            };
            let size =
                (u32::from_le_bytes([header[0], header[1], header[2], header[3]]) >> 4) & 0xFF_FFFF;
            let refs = size
                .checked_sub(4)
                .and_then(|len| elf.read(entry + 4, len as usize))
                .map(<[u8]>::to_vec)
                .unwrap_or_default();
            variables.push((library.library.clone(), *nid, refs));
        }
    }
    let base = elf
        .module_info_segment()
        .map_or(0, |s| s.vaddr)
        .wrapping_add(shift);
    crate::modules::register(crate::modules::Record {
        uid: 0x0060_0001 + 2 * shift.wrapping_shr(20),
        name: info.name.clone(),
        attribute: info.attribute,
        version: info.version,
        start: info
            .exports
            .iter()
            .find(|e| e.library.is_none() && e.nid == divax_loader::module::NID_MODULE_START)
            .map_or(0, |e| e.address.wrapping_add(shift)),
        stop: 0,
        exidx: (
            base.wrapping_add(info.exidx.0),
            base.wrapping_add(info.exidx.1),
        ),
        extab: (
            base.wrapping_add(info.extab.0),
            base.wrapping_add(info.extab.1),
        ),
        tls: (
            if info.tls.2 != 0 {
                base.wrapping_add(info.tls.0)
            } else {
                0
            },
            info.tls.1,
            info.tls.2,
        ),
        segments: elf
            .loads()
            .map(|s| {
                (
                    s.vaddr.wrapping_add(shift),
                    s.memsz as u32,
                    s.filesz as u32,
                    s.flags,
                )
            })
            .collect(),
    });
    let (text_lo, text_hi) = elf.text().ok_or("no text segment")?;
    let code_end = imports
        .iter()
        .map(|(stub, ..)| *stub)
        .min()
        .unwrap_or(text_hi.wrapping_add(shift));
    Ok(Loaded {
        info,
        shift,
        code: (text_lo.wrapping_add(shift), code_end),
        imports,
        placements,
        variables,
    })
}

/// A bundled module and where it goes.
pub struct Bundled {
    pub name: &'static str,
    pub elf: Elf32,
    pub base: u32,
    /// How far above its linked addresses `base` is.
    pub shift: u32,
}

/// Where each bundled module that runs as guest code is placed. Recompiled code is translated for
/// exactly these addresses.
pub fn module_layout(dir: &Path) -> Result<Vec<Bundled>, String> {
    let mut out = Vec::new();
    let mut base = MODULE_BASE;
    for name in LLE_MODULES {
        let path = dir.join(format!("{name}.elf"));
        if !path.exists() {
            eprintln!("[boot] {name}: {} missing", path.display());
            continue;
        }
        let elf = Elf32::open(&path).map_err(|e| format!("{name}: {e}"))?;
        let lo = elf.loads().map(|s| s.vaddr).min().unwrap_or(0);
        let hi = elf
            .loads()
            .map(|s| s.vaddr + s.memsz as u32)
            .max()
            .unwrap_or(0);
        out.push(Bundled {
            name,
            elf,
            base,
            shift: base.wrapping_sub(lo),
        });
        base = (base + (hi - lo)).next_multiple_of(0x10_0000);
    }
    Ok(out)
}

/// Load `elf`, install `functions` with the native layer, and run `module_start`.
pub fn boot(elf: &Path, functions: &[(u32, GuestFn)]) -> Result<Outcome, String> {
    boot_with(elf, functions, &Config::from_env())
}

/// [`boot`] with the application tree and bundled modules given.
pub fn boot_with(
    elf: &Path,
    functions: &[(u32, GuestFn)],
    config: &Config,
) -> Result<Outcome, String> {
    let started = std::time::Instant::now();
    // The guest main thread owns physical core 0 (see `platform::guest_thread`):
    // it paces every guest frame, so it should neither migrate nor share a core.
    platform::guest_thread(0);
    devices::start_clock();
    let elf = Elf32::open(elf).map_err(|e| format!("ELF: {e}"))?;
    let mut mem = GuestMemory::new(GUEST_SPACE).map_err(|e| format!("memory: {e}"))?;
    let names = NidMap::bundled();
    let game = place(&elf, 0, &mut mem, &names)?;
    let module = game.info.clone();

    // The bundled modules that run as guest code, each above the last.
    let mut modules = Vec::new();
    if let Some(dir) = &config.modules {
        for m in module_layout(dir)? {
            let placed = place(&m.elf, m.shift, &mut mem, &names)?;
            modules::register_file(m.name, &placed.info.name);
            modules.push(placed);
            eprintln!("[boot] {} loaded at 0x{:08x}", m.name, m.base);
        }
    }
    if let Some(app0) = &config.app0 {
        io::mount("app0:", app0);
    }
    if let Some(ux0) = &config.ux0 {
        io::mount_writable("ux0:", ux0);
    }
    let saves = config.saves.clone().or_else(|| {
        let ux0 = config.ux0.as_ref()?;
        Some(ux0.join("user/00/savedata").join(&module.name))
    });
    if let Some(saves) = &saves {
        io::mount_writable("savedata0:", saves);
    }

    // Imports go to a loaded module's export when there is one; the rest are bound natively.
    let mut exported = std::collections::HashMap::new();
    for m in &modules {
        for e in &m.info.exports {
            if let Some(library) = &e.library {
                exported.insert((library.clone(), e.nid), e.address.wrapping_add(m.shift));
            }
        }
    }
    let mut program = Program::new().functions(functions);
    // A compiled program runs no interpreted code: every call reaches a recompiled function, a
    // bundled module or a native binding, and a jump anywhere else stops the thread by name.
    // The interpreter is only the plain (developer) binary's way to run a bare ELF; compiled
    // builds can opt back in with `DIVAX_INTERP=1` while a discovery gap is chased.
    let use_interp = functions.is_empty()
        || std::env::var_os("DIVAX_INTERP").is_some_and(|v| v != "0");
    if use_interp {
        program = program.fallback(interp::interpret);
        eprintln!(
            "[boot] {} compiled functions, interpreter fallback for the rest",
            functions.len()
        );
    } else {
        eprintln!(
            "[boot] {} compiled functions, native calls only (no interpreter)",
            functions.len()
        );
    }
    let mut resolved_imports = Vec::new();
    for m in std::iter::once(&game).chain(&modules) {
        program = program.code(m.code.0, m.code.1);
        for (stub, library, nid, name) in &m.imports {
            match exported.get(&(library.clone(), *nid)) {
                Some(&entry) => program = program.link(*stub, entry),
                None => {
                    if !functions.iter().any(|(a, _)| *a == *stub)
                        && let Some(func) = divax_native::resolve_import(name)
                    {
                        resolved_imports.push((*stub, func));
                    } else {
                        program = program.import(*stub, *nid, name.clone());
                    }
                }
            }
        }
    }
    if !resolved_imports.is_empty() {
        program = program.functions(&resolved_imports);
    }
    divax_native::gfx::install(&gxm::FRONTEND);
    divax_native::kernel::install(&divax_native::kernel::Platform {
        refresh_rate: devices::refresh_rate_hz,
        ctrl_read: devices::ctrl_read,
        touch_read: devices::touch_read,
        wait_vblank: devices::wait_vblank,
        set_frame_buffer: devices::set_frame_buffer,
        file_open: io::open_file,
        file_pread: io::pread_file,
        file_close: io::close_file,
        file_stat: io::stat_path,
        file_stat_fd: io::stat_fd,
        thread_create: kernel::thread_create,
        thread_start: kernel::thread_start,
        thread_wait_end: kernel::thread_wait_end,
        thread_delete: kernel::thread_delete,
        video: &divax_native::kernel::Video {
            query_mem_size: video::avc_query_mem_size,
            create: video::avc_create,
            decode: video::avc_decode,
            stop: video::avc_stop,
            available_size: video::avc_available_size,
            delete: video::avc_delete,
        },
        savedata: &apputil::STORAGE,
        spawn: kernel::spawn_guest,
        file_read: io::read_file,
        file_write: io::write_file,
        file_seek: io::seek_file,
        dir_open: io::open_dir,
        dir_read: io::read_dir,
        dir_close: io::close_dir,
        file_pwrite: io::pwrite_file,
        path_op: io::path_op,
        write_file: io::write_guest_file,
        thread_info: kernel::thread_info_at,
        load_module: modules::load_module,
        process_param: modules::process_param,
        module_info: modules::module_info,
    });
    exec::install(program);
    // Every import stub is linked or bound natively; one that is not stops the run if called.
    for (stub, name) in exec::unbound_imports() {
        eprintln!("[unbound] 0x{stub:08x} {name}");
    }

    // Variables: a loaded module's exported variable, the program's libc parameters for
    // `__sce_libcparam`, a guard word for `__stack_chk_guard`, else a stub word (as Vita3K).
    let process_param = module
        .exports
        .iter()
        .find(|e| e.nid == divax_loader::module::NID_PROCESS_PARAM)
        .map(|e| e.address);
    if let Some(p) = process_param {
        modules::set_process_param(p);
    }
    let mut variables = std::collections::HashMap::new();
    for m in &modules {
        for e in &m.info.exports {
            if let (Some(library), divax_loader::module::ExportKind::Variable) =
                (&e.library, e.kind)
            {
                variables.insert((library.clone(), e.nid), e.address.wrapping_add(m.shift));
            }
        }
    }
    for m in std::iter::once(&game).chain(&modules) {
        for (library, nid, refs) in &m.variables {
            let symbol = match (library.as_str(), *nid) {
                _ if variables.contains_key(&(library.clone(), *nid)) => {
                    variables[&(library.clone(), *nid)]
                }
                ("SceLibcParam", 0xDF08_4DFA) => process_param
                    .and_then(|p| mem.read_u32(p + 0x2C))
                    .unwrap_or(0),
                (_, 0x93B8_AA67) => {
                    let guard = runtime::driver_alloc(4);
                    let _ = mem.write_u32(guard, kernel::STACK_CHECK_GUARD);
                    guard
                }
                _ => {
                    eprintln!(
                        "[boot] {}: variable {library} 0x{nid:08x} not found",
                        m.info.name
                    );
                    let stub = runtime::driver_alloc(4);
                    let _ = mem.write_u32(stub, 0xDEAD_BEEF);
                    stub
                }
            };
            divax_loader::reloc::apply_variable(refs, &m.placements, symbol, &mut Patch(&mut mem))
                .map_err(|e| format!("{}: variable 0x{nid:08x}: {e}", m.info.name))?;
        }
    }

    let entry = game
        .entry(divax_loader::module::NID_MODULE_START)
        .map(|e| e & !1)
        .ok_or("no module_start")?;

    {
        let (start, filesz, memsz) = module.tls;
        let base = elf.module_info_segment().map_or(0, |seg| seg.vaddr);
        runtime::set_tls_template(base.wrapping_add(start), filesz, memsz);
    }
    kernel::init(&mem);
    let mut cpu = Cpu::new();
    cpu.r[13] = STACK_TOP - 16;
    cpu.fpscr = divax_rt::vfp::FPSCR_VITA_INITIAL;
    kernel::init_thread_tls(
        &mut cpu,
        &mut mem,
        kernel::MAIN_THREAD,
        (STACK_TOP - STACK_SIZE, STACK_TOP),
    );

    // The bundled modules start before the program, as the process loader starts them.
    for m in &modules {
        let Some(start) = m.entry(divax_loader::module::NID_MODULE_START) else {
            continue;
        };
        cpu.r[0] = 0;
        cpu.r[1] = 0;
        cpu.r[13] = STACK_TOP - 16;
        // module_start runs on a thread of its own on the Vita; ending it with
        // sceKernelExitThread(status) is a return of `status`.
        match exec::run(&mut cpu, &mut mem, start & !1) {
            Ok(()) => {}
            Err(Stop::ThreadExit { status }) => cpu.r[0] = status,
            Err(stop) => {
                peek(&mem);
                std::mem::forget(mem);
                return Ok(Outcome::Stopped(stop));
            }
        }
        eprintln!("[boot] {} module_start = 0x{:x}", m.info.name, cpu.r[0]);
    }

    cpu.r[0] = 0; // args
    cpu.r[1] = 0; // argp
    cpu.r[13] = STACK_TOP - 16;
    let result = match exec::run(&mut cpu, &mut mem, entry) {
        Err(Stop::ThreadExit { status }) => {
            cpu.r[0] = status;
            Ok(())
        }
        other => other,
    };
    // module_start returns once the game's threads are running: the process lives on with them,
    // until they end or `DIVAX_RUN_SECONDS` runs out.
    let outcome = match result {
        Ok(()) => {
            let value = cpu.r[0];
            let deadline = std::env::var("DIVAX_RUN_SECONDS")
                .ok()
                .and_then(|s| s.parse::<f64>().ok())
                .map(|s| started + std::time::Duration::from_secs_f64(s));
            let left = kernel::wait_other_threads(deadline);
            eprintln!(
                "[boot] module_start returned 0x{value:08x}; {} frames shown, {left} threads still running",
                devices::frames_shown()
            );
            Outcome::Returned(value)
        }
        Err(stop) => Outcome::Stopped(stop),
    };
    peek(&mem);
    // Threads may still be using guest memory: it lives as long as the process.
    std::mem::forget(mem);
    Ok(outcome)
}

/// `DIVAX_PEEK=addr:len,addr:len`: print guest memory words after the run, for debugging.
fn peek(mem: &GuestMemory) {
    let Ok(spec) = std::env::var("DIVAX_PEEK") else {
        return;
    };
    for item in spec.split(',') {
        let (addr, len) = item.split_once(':').unwrap_or((item, "16"));
        let parse = |t: &str| u32::from_str_radix(t.trim_start_matches("0x"), 16).ok();
        let (Some(addr), Some(len)) = (parse(addr), parse(len)) else {
            continue;
        };
        let words: Vec<String> = (0..len.div_ceil(4))
            .map(|i| {
                mem.read_u32(addr + 4 * i)
                    .map_or("????????".into(), |w| format!("{w:08x}"))
            })
            .collect();
        eprintln!("[peek] 0x{addr:08x}: {}", words.join(" "));
    }
}

/// Entry point for a generated guest program: `<program> <eboot.elf>`. Runs the guest on a
/// thread with a large host stack, since guest calls are host calls.
pub fn main(functions: &'static [(u32, GuestFn)]) -> i32 {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: <program> <eboot.elf>");
        return 2;
    };
    // Generated code unwinds to stop a guest thread; the stop is reported below, not as a panic.
    std::panic::set_hook(Box::new(|info| {
        if info.payload().downcast_ref::<Stop>().is_none() {
            eprintln!("{info}");
        }
    }));
    let worker = std::thread::Builder::new()
        .name("guest-main".into())
        .stack_size(256 << 20)
        .spawn(move || boot(Path::new(&path), functions))
        .expect("thread");
    match worker.join() {
        Ok(Ok(Outcome::Returned(value))) => {
            println!("module_start returned 0x{value:08x}");
            0
        }
        Ok(Ok(Outcome::Stopped(stop))) => {
            println!("stopped: {stop}");
            1
        }
        Ok(Err(error)) => {
            eprintln!("{error}");
            2
        }
        Err(_) => 3,
    }
}
