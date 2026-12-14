//! SceIo on the host: the Vita's devices (`app0:`, `ux0:`, `savedata0:`) mapped to host folders,
//! and file and directory descriptors.
//!
//! `app0:` is the decrypted application tree and is read-only, as on the Vita; the writable
//! devices live under the runtime's data folder. Error codes and `SceIoStat` contents follow
//! the standard SceIofilemgr ABI.

use divax_rt::GuestMemory;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

pub(crate) const SCE_ERROR_ERRNO_ENOENT: u32 = 0x8001_0002;
pub(crate) const SCE_ERROR_ERRNO_EBADF: u32 = 0x8001_0009;
pub(crate) const SCE_ERROR_ERRNO_EACCES: u32 = 0x8001_000D;
pub(crate) const SCE_ERROR_ERRNO_EEXIST: u32 = 0x8001_0011;
pub(crate) const SCE_ERROR_ERRNO_ENOTDIR: u32 = 0x8001_0014;
pub(crate) const SCE_ERROR_ERRNO_EISDIR: u32 = 0x8001_0015;
pub(crate) const SCE_ERROR_ERRNO_EINVAL: u32 = 0x8001_0016;
pub(crate) const SCE_ERROR_ERRNO_ENOTEMPTY: u32 = 0x8001_005A;

// Open flags.
const SCE_O_WRONLY: u32 = 0x0002;
const SCE_O_RDWR: u32 = 0x0003;
const SCE_O_APPEND: u32 = 0x0100;
const SCE_O_CREAT: u32 = 0x0200;
const SCE_O_TRUNC: u32 = 0x0400;
const SCE_O_EXCL: u32 = 0x0800;

// SceIoStat octal permission bits and attribute flags.
const SCE_S_IFDIR: u32 = 0o010000;
const SCE_S_IFREG: u32 = 0o020000;
const SCE_S_IRUSR: u32 = 0o000400;
const SCE_S_IXUSR: u32 = 0o000100;
const SCE_S_IRSYS: u32 = 0o000004;
const SCE_S_IXSYS: u32 = 0o000001;
const SCE_SO_IFDIR: u32 = 0x0010;
const SCE_SO_IFREG: u32 = 0x0020;

/// `sizeof(SceIoStat)`: mode, attr, size:i64, ctime, atime, mtime (16 bytes each), private[6].
const STAT_SIZE: u32 = 88;

/// Override returned by an external VFS hook for a guest read-only path.
#[derive(Debug, Clone)]
pub enum VfsOverride {
    Disk(PathBuf),
    Bytes(Vec<u8>),
}

type VfsResolveFn = fn(&str) -> Option<VfsOverride>;
type VfsPatchFn = fn(&str, &mut Vec<u8>) -> usize;

static VFS_RESOLVE: OnceLock<VfsResolveFn> = OnceLock::new();
static VFS_PATCH: OnceLock<VfsPatchFn> = OnceLock::new();

/// Register external VFS resolution and byte-patch hooks (used by `divax-sdk` via `divax-cli`).
pub fn set_vfs_hooks(resolve: VfsResolveFn, patch: VfsPatchFn) {
    let _ = VFS_RESOLVE.set(resolve);
    let _ = VFS_PATCH.set(patch);
}

fn is_readonly_device(path: &str) -> bool {
    path.len() >= 5 && path[..5].eq_ignore_ascii_case("app0:")
}

fn should_patch_candidate(path: &str, size: u64) -> bool {
    if size == 0 || size > 32 * 1024 * 1024 {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    lower.contains("str_array")
        || lower.ends_with(".str")
        || lower.ends_with(".txt")
        || lower.ends_with(".xml")
        || lower.ends_with(".json")
        || lower.ends_with(".toml")
        || lower.ends_with(".bin")
        || lower.ends_with(".farc")
        || lower.contains("menu")
        || lower.contains("lang")
        || lower.contains("str")
}

/// Apply fixed-length in-place replacements on string tables so Cross-Save/Network labels
/// become Custom Songs without changing file size or string offset tables.
pub fn patch_cross_save_labels(data: &mut [u8]) -> usize {
    const REPLACEMENTS: &[(&[u8], &[u8])] = &[
        (b"Cross-Save", b"CustomSong"),
        (b"CROSS-SAVE", b"CUSTOMSONG"),
        (b"Cross Save", b"CustomSong"),
        (b"Network Connection", b"Custom Songs      "),
    ];
    let mut hits = 0usize;
    for &(from, to) in REPLACEMENTS {
        debug_assert_eq!(from.len(), to.len());
        let mut i = 0;
        while i + from.len() <= data.len() {
            if &data[i..i + from.len()] == from {
                data[i..i + from.len()].copy_from_slice(to);
                hits += 1;
                i += from.len();
            } else {
                i += 1;
            }
        }
    }
    hits
}

fn patch_builtin_cross_save_labels(path: &str, data: &mut [u8]) -> usize {
    let lower = path.to_ascii_lowercase();
    if !lower.contains("str_array") && !lower.ends_with(".str") {
        return 0;
    }
    patch_cross_save_labels(data)
}

enum Fd {
    /// An open file. Reads and writes are positional, outside the table's lock: one thread's
    /// slow read (an SD card, a hard disk) never holds up another thread's I/O. The position is
    /// kept here, not by the system.
    File {
        file: Arc<File>,
        path: String,
        position: u64,
        /// Read-only (`app0:`): its reads go into the read profile ([`crate::prefetch`]).
        profiled: bool,
        append: bool,
    },
    /// An in-memory virtual or patched read-only file.
    Memory {
        bytes: Arc<Vec<u8>>,
        path: String,
        position: u64,
    },
    Dir {
        entries: Vec<(String, PathBuf)>,
        next: usize,
    },
}

#[derive(Default)]
struct Io {
    /// Device name (with the colon) → host folder, and whether it can be written.
    devices: HashMap<String, (PathBuf, bool)>,
    fds: HashMap<u32, Fd>,
    next_fd: u32,
}

fn io() -> MutexGuard<'static, Io> {
    static IO: OnceLock<Mutex<Io>> = OnceLock::new();
    IO.get_or_init(|| {
        Mutex::new(Io {
            next_fd: 0x0001_0001,
            ..Io::default()
        })
    })
    .lock()
    .unwrap_or_else(|e| e.into_inner())
}

/// Mount a host folder as a read-only device (`app0:`). Its files are read ahead from what
/// earlier runs read ([`crate::prefetch`]).
pub(crate) fn mount(device: &str, root: &Path) {
    io().devices
        .insert(device.to_string(), (root.to_path_buf(), false));
    if device == "app0:" {
        crate::prefetch::start(device, root);
        if trace() {
            // Every 2 s: how much the game read and how long it waited for the disk.
            let _ = std::thread::Builder::new().name("divax-io-trace".into()).spawn(|| loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                if let Some(line) = stats::take() {
                    eprintln!("[io] {line}");
                }
            });
        }
    }
}

/// Mount a host folder as a writable device (`ux0:`, `savedata0:`), creating it if needed.
pub(crate) fn mount_writable(device: &str, root: &Path) {
    let _ = std::fs::create_dir_all(root);
    io().devices
        .insert(device.to_string(), (root.to_path_buf(), true));
}

/// `DIVAX_TRACE_IO`: print every path the guest opens or stats.
fn trace() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_IO").is_some())
}

/// The host path of a guest path, and whether it may be written. `None` for an unknown device or
/// a path that leaves its device.
pub(crate) fn resolve(path: &str) -> Option<(PathBuf, bool)> {
    let colon = path.find(':')?;
    let (device, rest) = path.split_at(colon + 1);
    let io = io();
    let (root, writable) = io.devices.get(device)?;
    let mut host = root.clone();
    for part in rest.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => return None,
            part => host.push(part),
        }
    }
    Some((host, *writable))
}

fn error_code(error: &std::io::Error) -> u32 {
    use std::io::ErrorKind::*;
    match error.kind() {
        NotFound => SCE_ERROR_ERRNO_ENOENT,
        PermissionDenied => SCE_ERROR_ERRNO_EACCES,
        AlreadyExists => SCE_ERROR_ERRNO_EEXIST,
        NotADirectory => SCE_ERROR_ERRNO_ENOTDIR,
        IsADirectory => SCE_ERROR_ERRNO_EISDIR,
        DirectoryNotEmpty => SCE_ERROR_ERRNO_ENOTEMPTY,
        _ => SCE_ERROR_ERRNO_EINVAL,
    }
}

fn new_fd(fd: Fd) -> u32 {
    let mut io = io();
    let id = io.next_fd;
    io.next_fd += 2;
    io.fds.insert(id, fd);
    id
}

// ---- files ---------------------------------------------------------------------------------

/// A NUL-terminated guest path (at most 1024 bytes); `None` if it runs off mapped memory.
fn path_at(mem: &GuestMemory, addr: u32) -> Option<String> {
    let mut out = Vec::new();
    for at in addr..addr.saturating_add(1024) {
        match mem.read_u8(at)? {
            0 => break,
            byte => out.push(byte),
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// Open the guest path at `path` with SceIo `flags`: a descriptor, or an error code. The
/// platform's file open, for the native layer and `sceIoOpen`.
pub(crate) fn open_file(mem: &mut GuestMemory, path: u32, flags: u32) -> u32 {
    let Some(path) = path_at(mem, path) else {
        return SCE_ERROR_ERRNO_EINVAL;
    };
    let fd = open_path(&path, flags).unwrap_or_else(|code| code);
    if trace() {
        eprintln!("[io] open {path} 0x{flags:x} = 0x{fd:x}");
    }
    fd
}

fn open_path(path: &str, flags: u32) -> Result<u32, u32> {
    let access = flags & 3;
    let writes = access == SCE_O_WRONLY
        || access == SCE_O_RDWR
        || flags & (SCE_O_CREAT | SCE_O_TRUNC | SCE_O_APPEND) != 0;

    if !writes && is_readonly_device(path) {
        if let Some(resolve_fn) = VFS_RESOLVE.get() {
            match resolve_fn(path) {
                Some(VfsOverride::Bytes(bytes)) => {
                    return Ok(new_fd(Fd::Memory {
                        bytes: Arc::new(bytes),
                        path: path.to_string(),
                        position: 0,
                    }));
                }
                Some(VfsOverride::Disk(alt_host)) => {
                    let lower = path.to_ascii_lowercase();
                    let sequential = lower.ends_with(".ogg")
                        || lower.ends_with(".avc")
                        || lower.ends_with(".mp4")
                        || lower.ends_with(".at9");
                    let file = crate::platform::open_readonly_fast(&alt_host, sequential)
                        .map_err(|e| error_code(&e))?;
                    return Ok(new_fd(Fd::File {
                        file: Arc::new(file),
                        path: path.to_string(),
                        position: 0,
                        profiled: false,
                        append: false,
                    }));
                }
                None => {}
            }
        }
    }

    let (host, writable) = resolve(path).ok_or(SCE_ERROR_ERRNO_ENOENT)?;
    if writes && !writable {
        return Err(SCE_ERROR_ERRNO_EACCES);
    }
    if host.is_dir() {
        return Err(SCE_ERROR_ERRNO_EISDIR);
    }
    if !writable && !writes {
        if let Ok(meta) = std::fs::metadata(&host) {
            if should_patch_candidate(path, meta.len()) {
                if let Ok(mut buf) = std::fs::read(&host) {
                    let mut patched = patch_builtin_cross_save_labels(path, &mut buf);
                    if let Some(patch_fn) = VFS_PATCH.get() {
                        patched += patch_fn(path, &mut buf);
                    }
                    if patched > 0 {
                        return Ok(new_fd(Fd::Memory {
                            bytes: Arc::new(buf),
                            path: path.to_string(),
                            position: 0,
                        }));
                    }
                }
            }
        }
    }
    let file = if !writable && !writes {
        let lower = path.to_ascii_lowercase();
        let sequential = lower.ends_with(".ogg")
            || lower.ends_with(".avc")
            || lower.ends_with(".mp4")
            || lower.ends_with(".at9");
        crate::platform::open_readonly_fast(&host, sequential).map_err(|e| error_code(&e))?
    } else {
        let mut options = OpenOptions::new();
        options
            .read(access != SCE_O_WRONLY)
            .write(access == SCE_O_WRONLY || access == SCE_O_RDWR)
            .append(flags & SCE_O_APPEND != 0)
            .truncate(flags & SCE_O_TRUNC != 0);
        if flags & SCE_O_CREAT != 0 {
            if flags & SCE_O_EXCL != 0 {
                options.create_new(true);
            } else {
                options.create(true);
            }
        }
        options.open(&host).map_err(|e| error_code(&e))?
    };
    Ok(new_fd(Fd::File {
        file: Arc::new(file),
        path: path.to_string(),
        position: 0,
        profiled: !writable,
        append: flags & SCE_O_APPEND != 0,
    }))
}

/// Close a file descriptor: 0, or `EBADF`.
pub(crate) fn close_file(fd: u32) -> u32 {
    let mut io = io();
    if matches!(
        io.fds.get(&fd),
        Some(Fd::File { .. } | Fd::Memory { .. })
    ) {
        io.fds.remove(&fd);
        0
    } else {
        SCE_ERROR_ERRNO_EBADF
    }
}

/// What a read or write needs of an open file, taken under the table's lock and used outside it.
enum OpenKind {
    File(Arc<File>),
    Memory(Arc<Vec<u8>>),
}

struct Open {
    kind: OpenKind,
    path: String,
    position: u64,
    profiled: bool,
    append: bool,
}

fn open_fd(fd: u32) -> Result<Open, u32> {
    match io().fds.get(&fd) {
        Some(Fd::File {
            file,
            path,
            position,
            profiled,
            append,
        }) => Ok(Open {
            kind: OpenKind::File(file.clone()),
            path: path.clone(),
            position: *position,
            profiled: *profiled,
            append: *append,
        }),
        Some(Fd::Memory {
            bytes,
            path,
            position,
        }) => Ok(Open {
            kind: OpenKind::Memory(bytes.clone()),
            path: path.clone(),
            position: *position,
            profiled: false,
            append: false,
        }),
        _ => Err(SCE_ERROR_ERRNO_EBADF),
    }
}

/// Move file `fd`'s position to `to` (if it is still open).
fn set_position(fd: u32, to: u64) {
    match io().fds.get_mut(&fd) {
        Some(Fd::File { position, .. } | Fd::Memory { position, .. }) => *position = to,
        _ => {}
    }
}

/// `DIVAX_TRACE_IO`: reads slower than this are printed with their time.
const SLOW_READ: std::time::Duration = std::time::Duration::from_millis(8);

/// Read into `bytes` at `offset` until it is full or the file ends.
fn read_full_at(open: &Open, bytes: &mut [u8], offset: u64) -> Result<usize, u32> {
    let file = match &open.kind {
        OpenKind::Memory(mem_bytes) => {
            let start = (offset as usize).min(mem_bytes.len());
            let avail = mem_bytes.len() - start;
            let n = bytes.len().min(avail);
            bytes[..n].copy_from_slice(&mem_bytes[start..start + n]);
            return Ok(n);
        }
        OpenKind::File(file) => file,
    };
    if open.profiled {
        crate::prefetch::read_start();
    }
    let started = std::time::Instant::now();
    let mut done = 0;
    let mut result = Ok(());
    while done < bytes.len() {
        match crate::platform::read_at(file, &mut bytes[done..], offset + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                result = Err(error_code(&e));
                break;
            }
        }
    }
    if open.profiled {
        crate::prefetch::read_end(done as u64);
        crate::prefetch::note(&open.path, offset, done as u64);
    }
    let took = started.elapsed();
    stats::read(done as u64, took);
    if trace() && took >= SLOW_READ {
        eprintln!(
            "[io] slow read {} {} KiB at {offset}: {:.1} ms ({})",
            open.path,
            bytes.len() >> 10,
            took.as_secs_f32() * 1000.0,
            std::thread::current().name().unwrap_or("?")
        );
    }
    result.map(|()| done)
}

/// Counts of the game's reads, for the I/O summary `DIVAX_TRACE_IO` prints.
pub(crate) mod stats {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::time::Duration;

    static READS: AtomicU64 = AtomicU64::new(0);
    static BYTES: AtomicU64 = AtomicU64::new(0);
    static MICROS: AtomicU64 = AtomicU64::new(0);
    static SLOW: AtomicU64 = AtomicU64::new(0);
    static WORST: AtomicU64 = AtomicU64::new(0);

    pub(crate) fn read(bytes: u64, took: Duration) {
        let us = took.as_micros() as u64;
        READS.fetch_add(1, Relaxed);
        BYTES.fetch_add(bytes, Relaxed);
        MICROS.fetch_add(us, Relaxed);
        if took >= super::SLOW_READ {
            SLOW.fetch_add(1, Relaxed);
        }
        WORST.fetch_max(us, Relaxed);
    }

    /// "N reads, M MiB, T s in all, S slower than 8 ms, worst W ms", since the last call.
    pub(crate) fn take() -> Option<String> {
        let reads = READS.swap(0, Relaxed);
        if reads == 0 {
            return None;
        }
        Some(format!(
            "{reads} reads, {:.1} MiB, {:.2} s reading, {} slower than {} ms, worst {:.1} ms",
            BYTES.swap(0, Relaxed) as f64 / 1048576.0,
            MICROS.swap(0, Relaxed) as f64 / 1e6,
            SLOW.swap(0, Relaxed),
            super::SLOW_READ.as_millis(),
            WORST.swap(0, Relaxed) as f64 / 1000.0
        ))
    }
}

/// Read up to `size` bytes of file `fd` at its position into guest memory at `buf`: the count
/// read, or an error code. Straight into guest memory: no buffer, no copy.
pub(crate) fn read_file(mem: &mut GuestMemory, fd: u32, buf: u32, size: u32) -> u32 {
    let Some(bytes) = mem.slice_mut(buf, size) else {
        return SCE_ERROR_ERRNO_EINVAL;
    };
    let result = open_fd(fd).and_then(|open| {
        let n = read_full_at(&open, bytes, open.position)?;
        set_position(fd, open.position + n as u64);
        Ok(n)
    });
    result.map_or_else(|code| code, |n| n as u32)
}

/// Read up to `size` bytes at `offset` of file `fd` into guest memory at `buf`, leaving the file
/// position alone: the count read, or an error code.
pub(crate) fn pread_file(mem: &mut GuestMemory, fd: u32, buf: u32, size: u32, offset: u64) -> u32 {
    let Some(bytes) = mem.slice_mut(buf, size) else {
        return SCE_ERROR_ERRNO_EINVAL;
    };
    let result = open_fd(fd).and_then(|open| read_full_at(&open, bytes, offset));
    result.map_or_else(|code| code, |n| n as u32)
}

fn write_from(mem: &mut GuestMemory, fd: u32, buf: u32, size: u32, at: Option<u64>) -> u32 {
    let Some(bytes) = mem.read_bytes(buf, size) else {
        return SCE_ERROR_ERRNO_EINVAL;
    };
    let result = open_fd(fd).and_then(|open| {
        let OpenKind::File(ref file) = open.kind else {
            return Err(SCE_ERROR_ERRNO_EACCES);
        };
        if open.append && at.is_none() {
            // Appends go to the end, wherever that is now.
            let mut file_ref: &File = file;
            file_ref.write_all(&bytes).map_err(|e| error_code(&e))?;
            let end = file.metadata().map_err(|e| error_code(&e))?.len();
            set_position(fd, end);
            return Ok(bytes.len() as u32);
        }
        let offset = at.unwrap_or(open.position);
        let mut done = 0;
        while done < bytes.len() {
            match crate::platform::write_at(file, &bytes[done..], offset + done as u64) {
                Ok(0) => return Err(SCE_ERROR_ERRNO_EINVAL),
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(error_code(&e)),
            }
        }
        if at.is_none() {
            set_position(fd, offset + done as u64);
        }
        Ok(bytes.len() as u32)
    });
    result.unwrap_or_else(|code| code)
}

/// Write `size` bytes from guest memory at `buf` to file `fd` (standard output and error go to
/// the host's standard error): the count written, or an error code.
pub(crate) fn write_file(mem: &mut GuestMemory, fd: u32, buf: u32, size: u32) -> u32 {
    if fd == crate::modules::STDOUT || fd == crate::modules::STDERR {
        let bytes = mem.read_bytes(buf, size).unwrap_or_default();
        eprint!("[guest] {}", String::from_utf8_lossy(&bytes));
        return size;
    }
    write_from(mem, fd, buf, size, None)
}

/// Write `size` bytes from guest memory at `buf` to file `fd` at `offset`, leaving its position.
pub(crate) fn pwrite_file(mem: &mut GuestMemory, fd: u32, buf: u32, size: u32, offset: u64) -> u32 {
    write_from(mem, fd, buf, size, Some(offset))
}

/// `kernel::Platform::path_op`: make or remove a directory, remove or rename a file.
pub(crate) fn path_op(
    mem: &mut GuestMemory,
    op: divax_native::kernel::PathOp,
    path: u32,
    to: u32,
) -> u32 {
    use divax_native::kernel::PathOp;
    let host = |p: u32| -> Result<PathBuf, u32> {
        let path = path_at(mem, p).ok_or(SCE_ERROR_ERRNO_EINVAL)?;
        match resolve(&path) {
            Some((host, true)) => Ok(host),
            Some((_, false)) => Err(SCE_ERROR_ERRNO_EACCES),
            None => Err(SCE_ERROR_ERRNO_ENOENT),
        }
    };
    let done = |r: std::io::Result<()>| r.map_or_else(|e| error_code(&e), |()| 0);
    let from = match host(path) {
        Ok(h) => h,
        Err(code) => return code,
    };
    match op {
        PathOp::Mkdir => done(std::fs::create_dir(from)),
        PathOp::Rmdir => done(std::fs::remove_dir(from)),
        PathOp::Remove => done(std::fs::remove_file(from)),
        PathOp::Rename => match host(to) {
            Ok(to) => done(std::fs::rename(from, to)),
            Err(code) => code,
        },
    }
}

/// `kernel::Platform::write_file`: a whole file at a writable guest path, with its directory.
pub(crate) fn write_guest_file(path: &str, bytes: &[u8]) -> bool {
    resolve(path)
        .and_then(|(host, writable)| {
            if !writable {
                return None;
            }
            std::fs::create_dir_all(host.parent()?).ok()?;
            std::fs::write(&host, bytes).ok()
        })
        .is_some()
}

/// Move file `fd`'s position: the new position, or an error code sign-extended to 64 bits.
pub(crate) fn seek_file(fd: u32, offset: i64, whence: u32) -> u64 {
    let result = open_fd(fd).and_then(|open| {
        let file_len = || -> Result<u64, u32> {
            match &open.kind {
                OpenKind::File(file) => Ok(file.metadata().map_err(|e| error_code(&e))?.len()),
                OpenKind::Memory(bytes) => Ok(bytes.len() as u64),
            }
        };
        let base = match whence {
            0 => 0,
            1 => open.position as i64,
            2 => file_len()? as i64,
            _ => return Err(SCE_ERROR_ERRNO_EINVAL),
        };
        let to = base.checked_add(offset).filter(|&p| p >= 0).ok_or(SCE_ERROR_ERRNO_EINVAL)?;
        set_position(fd, to as u64);
        Ok(to as u64)
    });
    match result {
        Ok(position) => position,
        Err(code) => u64::from(code) | 0xFFFF_FFFF_0000_0000,
    }
}

// ---- stat ----------------------------------------------------------------------------------

/// A host time as a `SceDateTime` in UTC.
fn date_time(time: std::time::SystemTime) -> [u8; 16] {
    let micros = time
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64);
    crate::rtc::date_time(crate::rtc::UNIX_EPOCH_TICKS + micros)
}

fn stat_bytes(host: &Path) -> Result<Vec<u8>, u32> {
    let meta = std::fs::metadata(host).map_err(|e| error_code(&e))?;
    let (mode, attr) = if meta.is_dir() {
        (
            SCE_S_IRUSR | SCE_S_IRSYS | SCE_S_IFDIR | SCE_S_IXUSR | SCE_S_IXSYS,
            SCE_SO_IFDIR,
        )
    } else {
        (SCE_S_IRUSR | SCE_S_IRSYS | SCE_S_IFREG, SCE_SO_IFREG)
    };
    let size = if meta.is_dir() { 0 } else { meta.len() };
    let mut out = Vec::with_capacity(STAT_SIZE as usize);
    out.extend_from_slice(&mode.to_le_bytes());
    out.extend_from_slice(&attr.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    let now = std::time::SystemTime::now();
    out.extend_from_slice(&date_time(meta.created().unwrap_or(now)));
    out.extend_from_slice(&date_time(meta.accessed().unwrap_or(now)));
    out.extend_from_slice(&date_time(meta.modified().unwrap_or(now)));
    out.resize(STAT_SIZE as usize, 0);
    Ok(out)
}

fn stat_memory_bytes(len: usize) -> Vec<u8> {
    let mode = SCE_S_IRUSR | SCE_S_IRSYS | SCE_S_IFREG;
    let attr = SCE_SO_IFREG;
    let size = len as u64;
    let mut out = Vec::with_capacity(STAT_SIZE as usize);
    out.extend_from_slice(&mode.to_le_bytes());
    out.extend_from_slice(&attr.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    let now = date_time(std::time::SystemTime::now());
    out.extend_from_slice(&now);
    out.extend_from_slice(&now);
    out.extend_from_slice(&now);
    out.resize(STAT_SIZE as usize, 0);
    out
}

/// `SceIoStat` of the guest path at `path` to `out`: 0, or an error code.
pub(crate) fn stat_path(mem: &mut GuestMemory, path: u32, out: u32) -> u32 {
    let Some(path) = path_at(mem, path) else {
        return SCE_ERROR_ERRNO_EINVAL;
    };
    let result = 'stat: {
        if is_readonly_device(&path) {
            if let Some(resolve_fn) = VFS_RESOLVE.get() {
                match resolve_fn(&path) {
                    Some(VfsOverride::Bytes(bytes)) => break 'stat Ok(stat_memory_bytes(bytes.len())),
                    Some(VfsOverride::Disk(alt_host)) => break 'stat stat_bytes(&alt_host),
                    None => {}
                }
            }
        }
        resolve(&path)
            .ok_or(SCE_ERROR_ERRNO_ENOENT)
            .and_then(|(host, _)| stat_bytes(&host))
    };
    if trace() {
        eprintln!(
            "[io] stat {path} = {}",
            if result.is_ok() { "found" } else { "missing" }
        );
    }
    put_stat(mem, out, result)
}

fn put_stat(mem: &mut GuestMemory, out: u32, result: Result<Vec<u8>, u32>) -> u32 {
    match result {
        Ok(bytes) if mem.write_bytes(out, &bytes).is_some() => 0,
        Ok(_) => SCE_ERROR_ERRNO_EINVAL,
        Err(code) => code,
    }
}

/// `SceIoStat` of open file `fd` to `out`: 0, or an error code.
pub(crate) fn stat_fd(mem: &mut GuestMemory, fd: u32, out: u32) -> u32 {
    enum StatTarget {
        Memory(usize),
        Path(String),
    }
    let target = match io().fds.get(&fd) {
        Some(Fd::Memory { bytes, .. }) => Ok(StatTarget::Memory(bytes.len())),
        Some(Fd::File { path, .. }) => Ok(StatTarget::Path(path.clone())),
        _ => Err(SCE_ERROR_ERRNO_EBADF),
    };
    let result = target.and_then(|t| match t {
        StatTarget::Memory(len) => Ok(stat_memory_bytes(len)),
        StatTarget::Path(path) => {
            if is_readonly_device(&path) {
                if let Some(resolve_fn) = VFS_RESOLVE.get() {
                    if let Some(VfsOverride::Disk(alt_host)) = resolve_fn(&path) {
                        return stat_bytes(&alt_host);
                    }
                }
            }
            resolve(&path)
                .ok_or(SCE_ERROR_ERRNO_EBADF)
                .and_then(|(host, _)| stat_bytes(&host))
        }
    });
    put_stat(mem, out, result)
}

// ---- directories ---------------------------------------------------------------------------

/// Open the guest directory at `path`: a descriptor, or an error code.
pub(crate) fn open_dir(mem: &mut GuestMemory, path: u32) -> u32 {
    let Some(path) = path_at(mem, path) else {
        return SCE_ERROR_ERRNO_EINVAL;
    };
    let result = resolve(&path)
        .ok_or(SCE_ERROR_ERRNO_ENOENT)
        .and_then(|(host, _)| {
            let mut entries: Vec<(String, PathBuf)> = std::fs::read_dir(&host)
                .map_err(|e| error_code(&e))?
                .filter_map(Result::ok)
                .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
                .collect();
            entries.sort();
            Ok(new_fd(Fd::Dir { entries, next: 0 }))
        });
    if trace() {
        eprintln!("[io] dopen {path} = {result:x?}");
    }
    result.unwrap_or_else(|code| code)
}

/// The next entry of directory `fd` as a `SceIoDirent` to `out`: 1, 0 at the end, or an error
/// code.
pub(crate) fn read_dir(mem: &mut GuestMemory, fd: u32, out: u32) -> u32 {
    let entry = {
        let mut io = io();
        match io.fds.get_mut(&fd) {
            Some(Fd::Dir { entries, next }) => {
                let entry = entries.get(*next).cloned();
                *next += 1;
                Ok(entry)
            }
            _ => Err(SCE_ERROR_ERRNO_EBADF),
        }
    };
    match entry {
        Err(code) => code,
        Ok(None) => 0,
        Ok(Some((name, host))) => {
            let mut bytes = stat_bytes(&host).unwrap_or_else(|_| vec![0; STAT_SIZE as usize]);
            let mut name = name.into_bytes();
            name.truncate(255);
            name.resize(256, 0);
            bytes.extend_from_slice(&name);
            bytes.extend_from_slice(&0u32.to_le_bytes());
            if mem.write_bytes(out, &bytes).is_some() {
                1
            } else {
                SCE_ERROR_ERRNO_EINVAL
            }
        }
    }
}

/// Close directory `fd`: 0, or `EBADF`.
pub(crate) fn close_dir(fd: u32) -> u32 {
    if matches!(io().fds.remove(&fd), Some(Fd::Dir { .. })) {
        0
    } else {
        SCE_ERROR_ERRNO_EBADF
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_on_their_device() {
        let root = std::env::temp_dir().join(format!("divax-io-{}", std::process::id()));
        mount("tst0:", &root);
        assert_eq!(
            resolve("tst0:a/b.bin").unwrap().0,
            root.join("a").join("b.bin")
        );
        assert_eq!(
            resolve("tst0:/a//./b.bin").unwrap().0,
            root.join("a").join("b.bin")
        );
        assert!(resolve("tst0:../etc/passwd").is_none());
        assert!(resolve("nope0:x").is_none());
    }

    #[test]
    fn platform_file_calls_read_at_an_offset() {
        let root = std::env::temp_dir().join(format!("divax-io-pread-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("data.bin"), b"0123456789").unwrap();
        mount("prd0:", &root);
        let mut mem = GuestMemory::new(0x4000).unwrap();
        mem.write_bytes(0x100, b"prd0:data.bin\0").unwrap();

        let fd = open_file(&mut mem, 0x100, 0);
        assert!(fd < 0x8000_0000, "open: 0x{fd:x}");
        assert_eq!(pread_file(&mut mem, fd, 0x200, 4, 3), 4);
        assert_eq!(mem.read_bytes(0x200, 4).unwrap(), b"3456");
        // Past the end: what is left, then nothing.
        assert_eq!(pread_file(&mut mem, fd, 0x200, 8, 8), 2);
        assert_eq!(pread_file(&mut mem, fd, 0x200, 8, 20), 0);
        assert_eq!(stat_fd(&mut mem, fd, 0x300), 0);
        assert_eq!(mem.read_bytes(0x308, 4).unwrap(), 10u32.to_le_bytes());
        assert_eq!(close_file(fd), 0);
        assert_eq!(close_file(fd), SCE_ERROR_ERRNO_EBADF);
        assert_eq!(pread_file(&mut mem, fd, 0x200, 4, 0), SCE_ERROR_ERRNO_EBADF);
        let _ = std::fs::remove_dir_all(&root);
    }
}
