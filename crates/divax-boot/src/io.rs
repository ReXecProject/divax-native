//! SceIo on the host: the Vita's devices (`app0:`, `ux0:`, `savedata0:`) mapped to host folders,
//! and file and directory descriptors.
//!
//! `app0:` is the decrypted application tree and is read-only, as on the Vita; the writable
//! devices live under the emulator's data folder. Error codes and `SceIoStat` contents follow
//! Vita3K's `io/src/io.cpp`.

use crate::hle::{arg, cstr, read, write, write_u32};
use divax_rt::{Cpu, GuestMemory};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

pub const SCE_ERROR_ERRNO_ENOENT: u32 = 0x8001_0002;
pub const SCE_ERROR_ERRNO_EBADF: u32 = 0x8001_0009;
pub const SCE_ERROR_ERRNO_EACCES: u32 = 0x8001_000D;
pub const SCE_ERROR_ERRNO_EEXIST: u32 = 0x8001_0011;
pub const SCE_ERROR_ERRNO_ENOTDIR: u32 = 0x8001_0014;
pub const SCE_ERROR_ERRNO_EISDIR: u32 = 0x8001_0015;
pub const SCE_ERROR_ERRNO_EINVAL: u32 = 0x8001_0016;
pub const SCE_ERROR_ERRNO_ENOTEMPTY: u32 = 0x8001_005A;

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
pub fn mount(device: &str, root: &Path) {
    io().devices
        .insert(device.to_string(), (root.to_path_buf(), false));
}

/// Mount a host folder as a writable device (`ux0:`, `savedata0:`), creating it if needed.
pub fn mount_writable(device: &str, root: &Path) {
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

fn guest_path(cpu: &mut Cpu, mem: &GuestMemory, addr: u32) -> String {
    String::from_utf8_lossy(&cstr(cpu, mem, addr, 1024)).into_owned()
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

/// `SceUID sceIoOpen(const char *path, int flags, SceMode mode)`.
pub fn open(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (path_ptr, flags) = (cpu.r[0], cpu.r[1]);
    let path = guest_path(cpu, mem, path_ptr);
    cpu.r[0] = match open_path(&path, flags) {
        Ok(fd) => fd,
        Err(code) => code,
    };
    if trace() {
        eprintln!("[io] open {path} 0x{flags:x} = 0x{:x}", cpu.r[0]);
    }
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

/// `int sceIoClose(SceUID fd)`.
pub fn close(cpu: &mut Cpu, _: &mut GuestMemory) {
    let found = matches!(io().fds.remove(&cpu.r[0]), Some(Fd::File { .. }));
    cpu.r[0] = if found { 0 } else { SCE_ERROR_ERRNO_EBADF };
}

fn with_file<T>(fd: u32, f: impl FnOnce(&mut File) -> Result<T, u32>) -> Result<T, u32> {
    let mut io = io();
    match io.fds.get_mut(&fd) {
        Some(Fd::File { file, .. }) => f(file),
        _ => Err(SCE_ERROR_ERRNO_EBADF),
    }
}

fn read_into(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    fd: u32,
    buf: u32,
    size: u32,
    at: Option<u64>,
) -> u32 {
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
        Ok(n) => {
            write(cpu, mem, buf, &bytes[..n]);
            n as u32
        }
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

/// `SceSSize sceIoRead(SceUID fd, void *buf, SceSize nbyte)`.
pub fn read_fd(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (fd, buf, size) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    cpu.r[0] = read_into(cpu, mem, fd, buf, size, None);
}

/// `SceSSize sceIoPread(SceUID fd, void *buf, SceSize nbyte, SceOff offset)`: the 64-bit offset
/// is on the stack.
pub fn pread(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (fd, buf, size) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let offset = u64::from(arg(cpu, mem, 4)) | (u64::from(arg(cpu, mem, 5)) << 32);
    cpu.r[0] = read_into(cpu, mem, fd, buf, size, Some(offset));
}

fn write_from(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    fd: u32,
    buf: u32,
    size: u32,
    at: Option<u64>,
) -> u32 {
    let bytes = read(cpu, mem, buf, size);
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

/// `SceSSize sceIoWrite(SceUID fd, const void *buf, SceSize nbyte)`.
pub fn write_fd(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (fd, buf, size) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    if fd == crate::modules::STDOUT || fd == crate::modules::STDERR {
        let bytes = read(cpu, mem, buf, size);
        eprint!("[guest] {}", String::from_utf8_lossy(&bytes));
        cpu.r[0] = size;
        return;
    }
    cpu.r[0] = write_from(cpu, mem, fd, buf, size, None);
}

/// `SceSSize sceIoPwrite(SceUID fd, const void *buf, SceSize nbyte, SceOff offset)`.
pub fn pwrite(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (fd, buf, size) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let offset = u64::from(arg(cpu, mem, 4)) | (u64::from(arg(cpu, mem, 5)) << 32);
    cpu.r[0] = write_from(cpu, mem, fd, buf, size, Some(offset));
}

/// `SceOff sceIoLseek(SceUID fd, SceOff offset, int whence)`: the offset is in r2:r3, whence on
/// the stack; the result is 64-bit in r0:r1.
pub fn lseek(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let fd = cpu.r[0];
    let offset = (u64::from(cpu.r[2]) | (u64::from(cpu.r[3]) << 32)) as i64;
    let whence = arg(cpu, mem, 4);
    let result = with_file(fd, |file| {
        let from = match whence {
            0 => SeekFrom::Start(offset.max(0) as u64),
            1 => SeekFrom::Current(offset),
            2 => SeekFrom::End(offset),
            _ => return Err(SCE_ERROR_ERRNO_EINVAL),
        };
        file.seek(from).map_err(|e| error_code(&e))
    });
    let value = match result {
        Ok(position) => position,
        Err(code) => u64::from(code) | 0xFFFF_FFFF_0000_0000,
    };
    cpu.r[0] = value as u32;
    cpu.r[1] = (value >> 32) as u32;
}

/// Calls that reach storage the host already keeps consistent: `sceIoSync`, `sceIoSyncByFd`,
/// `sceIoIoctl`, `sceIoChstat`.
pub fn accept(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = 0;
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

/// `int sceIoGetstat(const char *path, SceIoStat *stat)`.
pub fn getstat(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (path_ptr, out) = (cpu.r[0], cpu.r[1]);
    let path = guest_path(cpu, mem, path_ptr);
    let result = resolve(&path)
        .ok_or(SCE_ERROR_ERRNO_ENOENT)
        .and_then(|(host, _)| stat_bytes(&host));
    if trace() {
        eprintln!(
            "[io] stat {path} = {}",
            if result.is_ok() { "var" } else { "yok" }
        );
    }
    cpu.r[0] = match result {
        Ok(bytes) => {
            write(cpu, mem, out, &bytes);
            0
        }
        Err(code) => code,
    };
}

/// `int sceIoGetstatByFd(SceUID fd, SceIoStat *stat)`.
pub fn getstat_by_fd(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (fd, out) = (cpu.r[0], cpu.r[1]);
    let path = match io().fds.get(&fd) {
        Some(Fd::File { path, .. }) => Some(path.clone()),
        _ => None,
    };
    let result = path
        .and_then(|p| resolve(&p))
        .ok_or(SCE_ERROR_ERRNO_EBADF)
        .and_then(|(host, _)| stat_bytes(&host));
    cpu.r[0] = match result {
        Ok(bytes) => {
            write(cpu, mem, out, &bytes);
            0
        }
        Err(code) => code,
    };
}

// ---- directories ---------------------------------------------------------------------------

/// `SceUID sceIoDopen(const char *path)`.
pub fn dopen(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let path_ptr = cpu.r[0];
    let path = guest_path(cpu, mem, path_ptr);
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
    cpu.r[0] = result.unwrap_or_else(|code| code);
}

/// `int sceIoDread(SceUID fd, SceIoDirent *entry)`: 1 with an entry, 0 at the end.
pub fn dread(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (fd, out) = (cpu.r[0], cpu.r[1]);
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
    cpu.r[0] = match entry {
        Err(code) => code,
        Ok(None) => 0,
        Ok(Some((name, host))) => {
            let mut bytes = stat_bytes(&host).unwrap_or_else(|_| vec![0; STAT_SIZE as usize]);
            let mut name = name.into_bytes();
            name.truncate(255);
            name.resize(256, 0);
            bytes.extend_from_slice(&name);
            write(cpu, mem, out, &bytes);
            write_u32(cpu, mem, out + STAT_SIZE + 256, 0);
            1
        }
    };
}

/// `int sceIoDclose(SceUID fd)`.
pub fn dclose(cpu: &mut Cpu, _: &mut GuestMemory) {
    let found = matches!(io().fds.remove(&cpu.r[0]), Some(Fd::Dir { .. }));
    cpu.r[0] = if found { 0 } else { SCE_ERROR_ERRNO_EBADF };
}

fn writable_path(cpu: &mut Cpu, mem: &GuestMemory, addr: u32) -> Result<PathBuf, u32> {
    let path = guest_path(cpu, mem, addr);
    match resolve(&path) {
        None => Err(SCE_ERROR_ERRNO_ENOENT),
        Some((_, false)) => Err(SCE_ERROR_ERRNO_EACCES),
        Some((host, true)) => Ok(host),
    }
}

/// `int sceIoMkdir(const char *path, SceMode mode)`.
pub fn mkdir(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let path = cpu.r[0];
    cpu.r[0] = match writable_path(cpu, mem, path) {
        Ok(host) => std::fs::create_dir(host).map_or_else(|e| error_code(&e), |()| 0),
        Err(code) => code,
    };
}

/// `int sceIoRmdir(const char *path)`.
pub fn rmdir(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let path = cpu.r[0];
    cpu.r[0] = match writable_path(cpu, mem, path) {
        Ok(host) => std::fs::remove_dir(host).map_or_else(|e| error_code(&e), |()| 0),
        Err(code) => code,
    };
}

/// `int sceIoRemove(const char *path)`.
pub fn remove(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let path = cpu.r[0];
    cpu.r[0] = match writable_path(cpu, mem, path) {
        Ok(host) => std::fs::remove_file(host).map_or_else(|e| error_code(&e), |()| 0),
        Err(code) => code,
    };
}

/// `int sceIoRename(const char *from, const char *to)`.
pub fn rename(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (from, to) = (cpu.r[0], cpu.r[1]);
    let from = writable_path(cpu, mem, from);
    let to = writable_path(cpu, mem, to);
    cpu.r[0] = match (from, to) {
        (Ok(a), Ok(b)) => std::fs::rename(a, b).map_or_else(|e| error_code(&e), |()| 0),
        (Err(code), _) | (_, Err(code)) => code,
    };
}

/// `int sceIoDevctl(const char *dev, unsigned cmd, const void *in, SceSize inlen, void *out,
/// SceSize outlen)`: 0x3001 asks for a device's capacity (`SceIoDevInfo`: max and free size as
/// 64-bit, cluster size); the answer is a roomy card.
pub fn devctl(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let command = cpu.r[1];
    let out = arg(cpu, mem, 4);
    let out_len = arg(cpu, mem, 5);
    if command == 0x3001 && out != 0 && out_len >= 0x18 {
        let mut info = Vec::with_capacity(out_len as usize);
        info.extend_from_slice(&(16u64 << 30).to_le_bytes());
        info.extend_from_slice(&(8u64 << 30).to_le_bytes());
        info.extend_from_slice(&0x8000u32.to_le_bytes());
        info.resize(out_len.min(0x28) as usize, 0);
        write(cpu, mem, out, &info);
    }
    cpu.r[0] = 0;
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
}
