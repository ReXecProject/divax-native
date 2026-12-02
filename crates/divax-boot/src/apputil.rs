//! SceAppUtil on the host: save data in `savedata0:` and its slot parameters, following Vita3K's
//! `modules/SceAppUtil`. A slot's parameters are kept in `savedata0:sce_sys/slot<N>.bin` (the
//! 844-byte `SceAppUtilSaveDataSlotParam`).

use crate::hle::{arg, cstr, read, read_u32, write, write_u32};
use crate::io::resolve;
use divax_rt::{Cpu, GuestMemory};
use std::path::PathBuf;

const SCE_APPUTIL_ERROR_PARAMETER: u32 = 0x8010_0600;
const SCE_APPUTIL_ERROR_SAVEDATA_SLOT_NOT_FOUND: u32 = 0x8010_0641;
const SCE_APPUTIL_ERROR_SAVEDATA_NO_SPACE_FS: u32 = 0x8010_0648;
const SLOT_MAX: u32 = 0x100;
/// `sizeof(SceAppUtilSaveDataSlotParam)`; `modifiedTime` is at 780.
const SLOT_PARAM_SIZE: u32 = 844;
const SLOT_MODIFIED_TIME: usize = 780;

/// Calls with nothing to do here: init and shutdown, mounting `savedata0:` (mounted at boot),
/// music and photo libraries (none).
pub fn accept(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = 0;
}

/// `sceAppUtilInit(SceAppUtilInitParam *init, SceAppUtilBootParam *boot)`: the boot parameters
/// (attribute, app version, reserved) say a normal launch: all zero.
pub fn init(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let boot = cpu.r[1];
    if boot != 0 {
        write(cpu, mem, boot, &[0u8; 40]);
    }
    cpu.r[0] = 0;
}

fn savedata(path: &str) -> Option<PathBuf> {
    resolve(&format!("savedata0:{path}")).map(|(host, _)| host)
}

fn slot_file(id: u32) -> Option<PathBuf> {
    savedata(&format!("sce_sys/slot{id}.bin"))
}

fn read_slot(id: u32) -> Option<Vec<u8>> {
    let bytes = std::fs::read(slot_file(id)?).ok()?;
    (bytes.len() == SLOT_PARAM_SIZE as usize).then_some(bytes)
}

/// A slot's parameters, if it is in use.
pub fn slot_param(id: u32) -> Option<Vec<u8>> {
    read_slot(id)
}

pub fn slot_exists(id: u32) -> bool {
    read_slot(id).is_some()
}

/// When a slot was last saved, in an order that compares: year, month, day, hour, minute, second,
/// microsecond.
pub fn slot_time(id: u32) -> [u32; 7] {
    let Some(param) = read_slot(id) else {
        return [0; 7];
    };
    let half = |i: usize| {
        let at = SLOT_MODIFIED_TIME + i * 2;
        u32::from(u16::from_le_bytes([param[at], param[at + 1]]))
    };
    let micros = half(6) | (half(7) << 16);
    [half(0), half(1), half(2), half(3), half(4), half(5), micros]
}

/// How a slot is called in a list: its title and when it was saved.
pub fn slot_title(id: u32) -> String {
    let Some(param) = read_slot(id) else {
        return format!("{id}: New saved data");
    };
    let text = |from: usize, len: usize| {
        let bytes: Vec<u8> = param[from..from + len]
            .iter()
            .copied()
            .take_while(|b| *b != 0)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let [year, month, day, hour, minute, ..] = slot_time(id);
    format!(
        "{id}: {} {}  {year:04}-{month:02}-{day:02} {hour:02}:{minute:02}",
        text(4, 64),
        text(68, 128)
    )
}

fn write_slot(id: u32, param: &[u8]) -> bool {
    let Some(path) = slot_file(id) else {
        return false;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(path, param).is_ok()
}

/// `int sceAppUtilSaveDataSlotGetParam(unsigned slotId, SceAppUtilSaveDataSlotParam *param,
/// SceAppUtilMountPoint *mountPoint)`.
pub fn slot_get_param(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (id, out) = (cpu.r[0], cpu.r[1]);
    cpu.r[0] = match read_slot(id) {
        Some(mut param) if out != 0 => {
            param[..4].copy_from_slice(&0u32.to_le_bytes());
            write(cpu, mem, out, &param);
            0
        }
        Some(_) => SCE_APPUTIL_ERROR_PARAMETER,
        None => SCE_APPUTIL_ERROR_SAVEDATA_SLOT_NOT_FOUND,
    };
}

/// `int sceAppUtilSaveDataSlotSetParam(unsigned slotId, SceAppUtilSaveDataSlotParam *param, ...)`:
/// only for a slot that exists.
pub fn slot_set_param(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (id, param) = (cpu.r[0], cpu.r[1]);
    if read_slot(id).is_none() {
        cpu.r[0] = SCE_APPUTIL_ERROR_SAVEDATA_SLOT_NOT_FOUND;
        return;
    }
    let bytes = read(cpu, mem, param, SLOT_PARAM_SIZE);
    cpu.r[0] = if write_slot(id, &bytes) {
        0
    } else {
        SCE_APPUTIL_ERROR_SAVEDATA_NO_SPACE_FS
    };
}

/// `int sceAppUtilSaveDataDataSave(SceAppUtilSaveDataFileSlot *slot, SceAppUtilSaveDataDataSaveItem
/// *files, unsigned count, SceAppUtilMountPoint *mountPoint, SceSize *requiredSizeKiB)`.
/// An item (64 bytes) is dataPath, buf, bufSize, pad, offset:i64, mode (0 file, 1 file then
/// truncate after it, 2 directory). The slot's parameters get the modification time.
pub fn data_save(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (slot, files, count) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let required = arg(cpu, mem, 4);
    let slot_id = if slot != 0 {
        Some(read_u32(cpu, mem, slot))
    } else {
        None
    };
    if slot_id.is_some_and(|id| id >= SLOT_MAX) {
        cpu.r[0] = SCE_APPUTIL_ERROR_PARAMETER;
        return;
    }
    if required != 0 {
        write_u32(cpu, mem, required, 0);
    }
    for i in 0..count {
        let item = files + i * 64;
        let path_ptr = read_u32(cpu, mem, item);
        let buf = read_u32(cpu, mem, item + 4);
        let size = read_u32(cpu, mem, item + 8);
        let offset = u64::from(read_u32(cpu, mem, item + 16))
            | (u64::from(read_u32(cpu, mem, item + 20)) << 32);
        let mode = read_u32(cpu, mem, item + 24);
        let path = String::from_utf8_lossy(&cstr(cpu, mem, path_ptr, 1024)).into_owned();
        let Some(host) = savedata(&path) else {
            cpu.r[0] = SCE_APPUTIL_ERROR_PARAMETER;
            return;
        };
        if let Some(dir) = host.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if mode == 2 {
            let _ = std::fs::create_dir_all(&host);
            continue;
        }
        let data = if buf != 0 {
            read(cpu, mem, buf, size)
        } else {
            Vec::new()
        };
        let ok = (|| -> std::io::Result<()> {
            use std::io::{Seek, SeekFrom, Write};
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&host)?;
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(&data)?;
            if mode == 1 {
                file.set_len(offset + u64::from(size))?;
            }
            Ok(())
        })();
        if ok.is_err() {
            cpu.r[0] = SCE_APPUTIL_ERROR_SAVEDATA_NO_SPACE_FS;
            return;
        }
    }
    if let (Some(id), true) = (slot_id, slot != 0) {
        let param_ptr = read_u32(cpu, mem, slot + 4);
        let mut param = if param_ptr != 0 {
            read(cpu, mem, param_ptr, SLOT_PARAM_SIZE)
        } else {
            match read_slot(id) {
                Some(p) => p,
                None => {
                    cpu.r[0] = 0;
                    return;
                }
            }
        };
        param[SLOT_MODIFIED_TIME..SLOT_MODIFIED_TIME + 16]
            .copy_from_slice(&crate::rtc::date_time(crate::rtc::current_tick()));
        if param_ptr != 0 {
            write(cpu, mem, param_ptr, &param);
        }
        if !write_slot(id, &param) {
            cpu.r[0] = SCE_APPUTIL_ERROR_SAVEDATA_NO_SPACE_FS;
            return;
        }
    }
    cpu.r[0] = 0;
}

/// `int sceAppUtilSaveDataDataRemove(SceAppUtilSaveDataFileSlot *slot,
/// SceAppUtilSaveDataRemoveItem *files, unsigned count, SceAppUtilMountPoint *mountPoint)`:
/// items (44 bytes) are dataPath, mode; mode 0 also deletes the slot.
pub fn data_remove(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (slot, files, count) = (cpu.r[0], cpu.r[1], cpu.r[2]);
    let slot_id = if slot != 0 {
        Some(read_u32(cpu, mem, slot))
    } else {
        None
    };
    if slot_id.is_some_and(|id| id >= SLOT_MAX) {
        cpu.r[0] = SCE_APPUTIL_ERROR_PARAMETER;
        return;
    }
    let mut first_mode = 1;
    for i in 0..count {
        let item = files + i * 44;
        let path_ptr = read_u32(cpu, mem, item);
        if i == 0 {
            first_mode = read_u32(cpu, mem, item + 4);
        }
        let path = String::from_utf8_lossy(&cstr(cpu, mem, path_ptr, 1024)).into_owned();
        if let Some(host) = savedata(&path) {
            if host.is_dir() {
                let _ = std::fs::remove_dir_all(host);
            } else {
                let _ = std::fs::remove_file(host);
            }
        }
    }
    if let (Some(id), 0) = (slot_id, first_mode)
        && let Some(file) = slot_file(id)
    {
        let _ = std::fs::remove_file(file);
    }
    cpu.r[0] = 0;
}

/// `int sceAppUtilDrmOpen(const SceAppUtilDrmAddcontId *dirName, mountPoint)`: no additional
/// content is installed.
pub fn drm_open(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = if cpu.r[0] == 0 {
        SCE_APPUTIL_ERROR_PARAMETER
    } else {
        crate::io::SCE_ERROR_ERRNO_ENOENT
    };
}

pub fn drm_close(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = if cpu.r[0] == 0 {
        SCE_APPUTIL_ERROR_PARAMETER
    } else {
        0x8010_0604 // SCE_APPUTIL_ERROR_NOT_MOUNTED
    };
}
