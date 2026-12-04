//! Save-data storage on the host for the native save-data layer (`divax_native::savedata`):
//! files under `savedata0:`, and each slot's parameters in `savedata0:sce_sys/slot<N>.bin` (the
//! 844-byte `SceAppUtilSaveDataSlotParam`), following Vita3K's `modules/SceAppUtil`.

use crate::io::resolve;
use std::path::PathBuf;

pub(crate) const STORAGE: divax_native::savedata::Storage = divax_native::savedata::Storage {
    read_slot,
    write_slot,
    remove_slot,
    write_file,
    make_dir,
    remove,
};

fn savedata(path: &str) -> Option<PathBuf> {
    resolve(&format!("savedata0:{path}")).map(|(host, _)| host)
}

fn slot_file(id: u32) -> Option<PathBuf> {
    savedata(&format!("sce_sys/slot{id}.bin"))
}

fn read_slot(id: u32) -> Option<Vec<u8>> {
    std::fs::read(slot_file(id)?).ok()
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

fn remove_slot(id: u32) {
    if let Some(file) = slot_file(id) {
        let _ = std::fs::remove_file(file);
    }
}

fn write_file(path: &str, offset: u64, data: &[u8], truncate: bool) -> bool {
    let Some(host) = savedata(path) else {
        return false;
    };
    if let Some(dir) = host.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    (|| -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&host)?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(data)?;
        if truncate {
            file.set_len(offset + data.len() as u64)?;
        }
        Ok(())
    })()
    .is_ok()
}

fn make_dir(path: &str) -> bool {
    savedata(path).is_some_and(|host| std::fs::create_dir_all(host).is_ok())
}

fn remove(path: &str) {
    if let Some(host) = savedata(path) {
        if host.is_dir() {
            let _ = std::fs::remove_dir_all(host);
        } else {
            let _ = std::fs::remove_file(host);
        }
    }
}
