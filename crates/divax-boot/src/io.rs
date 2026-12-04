//! SceIo on the host: the Vita's devices (`app0:`, `ux0:`, `savedata0:`) mapped to host folders,
//! and file and directory descriptors.
//!
//! `app0:` is the decrypted application tree and is read-only, as on the Vita; the writable
//! devices live under the emulator's data folder. Error codes and `SceIoStat` contents follow
//! Vita3K's `io/src/io.cpp`.

use divax_rt::GuestMemory;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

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

// Stat modes and attributes (octal modes, as in the SDK).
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

enum Fd {
    File {
        file: File,
        path: String,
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

/// Mount a host folder as a read-only device (`app0:`).
pub(crate) fn mount(device: &str, root: &Path) {
    io().devices
        .insert(device.to_string(), (root.to_path_buf(), false));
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
    let (host, writable) = resolve(path).ok_or(SCE_ERROR_ERRNO_ENOENT)?;
    let access = flags & 3;
    let writes = access == SCE_O_WRONLY
        || access == SCE_O_RDWR
        || flags & (SCE_O_CREAT | SCE_O_TRUNC | SCE_O_APPEND) != 0;
    if writes && !writable {
        return Err(SCE_ERROR_ERRNO_EACCES);
    }
    if host.is_dir() {
        return Err(SCE_ERROR_ERRNO_EISDIR);
    }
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
    let file = options.open(&host).map_err(|e| error_code(&e))?;
    Ok(new_fd(Fd::File {
        file,
        path: path.to_string(),
    }))
}

/// Close a file descriptor: 0, or `EBADF`.
pub(crate) fn close_file(fd: u32) -> u32 {
    let mut io = io();
    if matches!(io.fds.get(&fd), Some(Fd::File { .. })) {
        io.fds.remove(&fd);
        0
    } else {
        SCE_ERROR_ERRNO_EBADF
    }
}

fn with_file<T>(fd: u32, f: impl FnOnce(&mut File) -> Result<T, u32>) -> Result<T, u32> {
    let mut io = io();
    match io.fds.get_mut(&fd) {
        Some(Fd::File { file, .. }) => f(file),
        _ => Err(SCE_ERROR_ERRNO_EBADF),
    }
}

fn read_into(mem: &mut GuestMemory, fd: u32, buf: u32, size: u32, at: Option<u64>) -> u32 {
    let mut bytes = vec![0u8; size as usize];
    let result = with_file(fd, |file| {
        if let Some(offset) = at {
            // pread leaves the file position alone.
            let saved = file.stream_position().map_err(|e| error_code(&e))?;
            file.seek(SeekFrom::Start(offset))
                .map_err(|e| error_code(&e))?;
            let n = read_full(file, &mut bytes);
            file.seek(SeekFrom::Start(saved))
                .map_err(|e| error_code(&e))?;
            n
        } else {
            read_full(file, &mut bytes)
        }
    });
    match result {
        Ok(n) if n == 0 || mem.write_bytes(buf, &bytes[..n]).is_some() => n as u32,
        Ok(_) => SCE_ERROR_ERRNO_EINVAL,
        Err(code) => code,
    }
}

fn read_full(file: &mut File, bytes: &mut [u8]) -> Result<usize, u32> {
    let mut done = 0;
    while done < bytes.len() {
        match file.read(&mut bytes[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(error_code(&e)),
        }
    }
    Ok(done)
}

/// Read up to `size` bytes of file `fd` at its position into guest memory at `buf`: the count
/// read, or an error code.
pub(crate) fn read_file(mem: &mut GuestMemory, fd: u32, buf: u32, size: u32) -> u32 {
    read_into(mem, fd, buf, size, None)
}

/// Read up to `size` bytes at `offset` of file `fd` into guest memory at `buf`, leaving the file
/// position alone: the count read, or an error code.
pub(crate) fn pread_file(mem: &mut GuestMemory, fd: u32, buf: u32, size: u32, offset: u64) -> u32 {
    use std::os::unix::fs::FileExt;
    let mut bytes = vec![0u8; size as usize];
    let result = with_file(fd, |file| {
        let mut done = 0;
        while done < bytes.len() {
            match file.read_at(&mut bytes[done..], offset + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(error_code(&e)),
            }
        }
        Ok(done)
    });
    match result {
        Ok(n) if n == 0 || mem.write_bytes(buf, &bytes[..n]).is_some() => n as u32,
        Ok(_) => SCE_ERROR_ERRNO_EINVAL,
        Err(code) => code,
    }
}

fn write_from(mem: &mut GuestMemory, fd: u32, buf: u32, size: u32, at: Option<u64>) -> u32 {
    let Some(bytes) = mem.read_bytes(buf, size) else {
        return SCE_ERROR_ERRNO_EINVAL;
    };
    let result = with_file(fd, |file| {
        let saved = match at {
            Some(offset) => {
                let saved = file.stream_position().map_err(|e| error_code(&e))?;
                file.seek(SeekFrom::Start(offset))
                    .map_err(|e| error_code(&e))?;
                Some(saved)
            }
            None => None,
        };
        file.write_all(&bytes).map_err(|e| error_code(&e))?;
        if let Some(saved) = saved {
            file.seek(SeekFrom::Start(saved))
                .map_err(|e| error_code(&e))?;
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
    let result = with_file(fd, |file| {
        let from = match whence {
            0 => SeekFrom::Start(offset.max(0) as u64),
            1 => SeekFrom::Current(offset),
            2 => SeekFrom::End(offset),
            _ => return Err(SCE_ERROR_ERRNO_EINVAL),
        };
        file.seek(from).map_err(|e| error_code(&e))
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

/// `SceIoStat` of the guest path at `path` to `out`: 0, or an error code.
pub(crate) fn stat_path(mem: &mut GuestMemory, path: u32, out: u32) -> u32 {
    let Some(path) = path_at(mem, path) else {
        return SCE_ERROR_ERRNO_EINVAL;
    };
    let result = resolve(&path)
        .ok_or(SCE_ERROR_ERRNO_ENOENT)
        .and_then(|(host, _)| stat_bytes(&host));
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
    let path = match io().fds.get(&fd) {
        Some(Fd::File { path, .. }) => Some(path.clone()),
        _ => None,
    };
    let result = path
        .and_then(|p| resolve(&p))
        .ok_or(SCE_ERROR_ERRNO_EBADF)
        .and_then(|(host, _)| stat_bytes(&host));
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
