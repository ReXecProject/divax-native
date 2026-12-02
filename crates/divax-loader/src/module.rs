//! The SCE module info block: what a Vita executable says about itself.
//!
//! Every Vita ELF carries one `SceModuleInfo` at the address `e_entry` encodes. It names the module
//! and points at two tables: exports (what this module offers to others, by NID) and imports (the
//! stubs the loader fills with another library's addresses). The formats are Sony's, and both
//! spellings of an import entry — the 0x34 one games use and the compact 0x24 one system modules use
//! — are read here.

use crate::elf::Elf32;
use crate::{Error, Result};

/// `module_start` — where the loader hands a module its process arguments.
pub const NID_MODULE_START: u32 = 0x935C_D196;
/// `module_stop`.
pub const NID_MODULE_STOP: u32 = 0x79F8_E492;
/// `module_exit`.
pub const NID_MODULE_EXIT: u32 = 0x9134_82A9;
/// The exported `sce_process_param` variable (process and libc parameters).
pub const NID_PROCESS_PARAM: u32 = 0x70FB_A1E7;

const MODULE_INFO_SIZE: usize = 0x34;
/// The block with the fields after the import range: module NID, TLS start/filesz/memsz, ...
const MODULE_INFO_FULL_SIZE: usize = 0x5C;
const NAME_LEN: usize = 27;
const MAX_ENTRIES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportKind {
    Function,
    Variable,
}

/// One row of the export table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Export {
    /// `None` for the unnamed library that holds `module_start`, `module_stop` and `module_exit`.
    pub library: Option<String>,
    pub nid: u32,
    /// As encoded: a function's Thumb bit is the low bit, a variable's is always clear.
    pub address: u32,
    pub kind: ExportKind,
}

impl Export {
    /// The entry address with the Thumb bit masked off.
    pub fn entry(&self) -> u32 {
        self.address & !1
    }

    pub fn is_thumb(&self) -> bool {
        self.kind == ExportKind::Function && self.address & 1 == 1
    }

    /// `module_start` and friends, for a readable report.
    pub fn special_name(&self) -> Option<&'static str> {
        match self.nid {
            NID_MODULE_START => Some("module_start"),
            NID_MODULE_STOP => Some("module_stop"),
            NID_MODULE_EXIT => Some("module_exit"),
            _ => None,
        }
    }
}

/// One imported function: its NID and the stub address the loader patches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportFunction {
    pub nid: u32,
    pub stub: u32,
}

/// One imported library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportLibrary {
    pub library: String,
    pub nid: u32,
    pub functions: Vec<ImportFunction>,
    /// NIDs only: a variable's reference table is resolved at load time, not here.
    pub variables: Vec<u32>,
    /// Per variable, the address of its reference table (a size header, then relocation entries
    /// that patch every use of the variable).
    pub variable_entries: Vec<u32>,
}

/// A parsed module info block and both of its tables.
#[derive(Debug, Clone)]
pub struct ModuleInfo {
    pub name: String,
    pub attribute: u16,
    pub version: u16,
    /// Link address of the block itself.
    pub address: u32,
    /// Export address range, as offsets from the block's segment.
    pub export_range: (u32, u32),
    /// Import address range, as offsets from the block's segment.
    pub import_range: (u32, u32),
    /// Thread-local storage template: start (offset from the block's segment), initialised size,
    /// total size. All zero when the module has none.
    pub tls: (u32, u32, u32),
    /// Exception index and table ranges (offsets from the block's segment), for unwinding.
    pub exidx: (u32, u32),
    pub extab: (u32, u32),
    pub exports: Vec<Export>,
    pub imports: Vec<ImportLibrary>,
}

impl ModuleInfo {
    /// Read the block and both tables out of a loaded executable.
    pub fn read(elf: &Elf32) -> Result<Self> {
        let address = elf
            .module_info_address()
            .ok_or_else(|| Error::Format("e_entry geçerli bir segment göstermiyor".into()))?;
        let block = elf
            .read(address, MODULE_INFO_SIZE)
            .ok_or(Error::Truncated("modül bilgisi bloğu okunamadı"))?;
        let attribute = u16::from_le_bytes([block[0], block[1]]);
        let version = u16::from_le_bytes([block[2], block[3]]);
        let raw_name = &block[4..4 + NAME_LEN];
        let length = raw_name
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(NAME_LEN);
        let name = String::from_utf8_lossy(&raw_name[..length]).into_owned();
        let export_range = (u32_at(block, 0x24)?, u32_at(block, 0x28)?);
        let import_range = (u32_at(block, 0x2C)?, u32_at(block, 0x30)?);
        let full = elf.read(address, MODULE_INFO_FULL_SIZE);
        let field = |at: usize| full.and_then(|f| u32_at(f, at).ok()).unwrap_or(0);
        let tls = (field(0x38), field(0x3C), field(0x40));
        let exidx = (field(0x4C), field(0x50));
        let extab = (field(0x54), field(0x58));

        let segment = elf
            .module_info_segment()
            .ok_or_else(|| Error::Format("modül bilgisi segmenti yok".into()))?;
        let exports = read_exports(elf, segment.vaddr, export_range)?;
        let imports = read_imports(elf, segment.vaddr, import_range)?;

        Ok(Self {
            name,
            attribute,
            version,
            address,
            export_range,
            import_range,
            tls,
            exidx,
            extab,
            exports,
            imports,
        })
    }

    /// Exported functions, Thumb bit included.
    pub fn exported_functions(&self) -> impl Iterator<Item = &Export> {
        self.exports
            .iter()
            .filter(|export| export.kind == ExportKind::Function)
    }

    /// Every import stub, as `(library, NID, stub)`.
    pub fn import_stubs(&self) -> impl Iterator<Item = (&str, u32, u32)> {
        self.imports.iter().flat_map(|library| {
            library
                .functions
                .iter()
                .map(move |function| (library.library.as_str(), function.nid, function.stub))
        })
    }

    pub fn imported_function_count(&self) -> usize {
        self.imports
            .iter()
            .map(|library| library.functions.len())
            .sum()
    }

    pub fn imported_variable_count(&self) -> usize {
        self.imports
            .iter()
            .map(|library| library.variables.len())
            .sum()
    }
}

fn read_exports(elf: &Elf32, base: u32, range: (u32, u32)) -> Result<Vec<Export>> {
    let mut exports = Vec::new();
    let mut at = base.wrapping_add(range.0);
    let end = base.wrapping_add(range.1);
    for _ in 0..MAX_ENTRIES {
        if at >= end {
            break;
        }
        let size = elf
            .u16(at)
            .ok_or(Error::Truncated("dışa aktarım girdisi"))? as u32;
        if size == 0 {
            break;
        }
        if size < 0x20 {
            return Err(Error::Format(format!(
                "dışa aktarım girdisi {size:#x} bayt, en az 0x20 olmalı"
            )));
        }
        let functions = elf
            .u16(at + 6)
            .ok_or(Error::Truncated("dışa aktarım sayısı"))? as usize;
        let variables = elf
            .u16(at + 8)
            .ok_or(Error::Truncated("dışa aktarım sayısı"))? as usize;
        let library = match elf.u32(at + 0x14) {
            Some(0) | None => None,
            Some(name) => elf.cstr(name),
        };
        let nids = elf.u32(at + 0x18).ok_or(Error::Truncated("NID tablosu"))?;
        let entries = elf
            .u32(at + 0x1C)
            .ok_or(Error::Truncated("girdi tablosu"))?;
        for index in 0..functions + variables {
            let nid = elf
                .u32(nids.wrapping_add(index as u32 * 4))
                .ok_or(Error::Truncated("NID"))?;
            let address = elf
                .u32(entries.wrapping_add(index as u32 * 4))
                .ok_or(Error::Truncated("girdi adresi"))?;
            exports.push(Export {
                library: library.clone(),
                nid,
                address,
                kind: if index < functions {
                    ExportKind::Function
                } else {
                    ExportKind::Variable
                },
            });
        }
        at = at.wrapping_add(size);
    }
    Ok(exports)
}

fn read_imports(elf: &Elf32, base: u32, range: (u32, u32)) -> Result<Vec<ImportLibrary>> {
    let mut imports = Vec::new();
    let mut at = base.wrapping_add(range.0);
    let end = base.wrapping_add(range.1);
    for _ in 0..MAX_ENTRIES {
        if at >= end {
            break;
        }
        let size = elf.u16(at).ok_or(Error::Truncated("içe aktarım girdisi"))? as u32;
        if size == 0 {
            break;
        }
        let functions = elf
            .u16(at + 6)
            .ok_or(Error::Truncated("içe aktarım sayısı"))? as usize;
        let variables = elf
            .u16(at + 8)
            .ok_or(Error::Truncated("içe aktarım sayısı"))? as usize;
        // Two spellings: games ship 0x34-byte entries, some system modules the compact 0x24 one.
        let fields = match size {
            0x34 => (0x10, 0x14, 0x1C, 0x20, 0x24, 0x28),
            0x24 => (0x0C, 0x10, 0x14, 0x18, 0x1C, 0x20),
            other => {
                return Err(Error::Format(format!(
                    "içe aktarım girdisi {other:#x} bayt: 0x24 ya da 0x34 bekleniyordu"
                )));
            }
        };
        let (nid_at, name_at, fn_nids, fn_stubs, var_nids, var_tables) = fields;
        let library_nid = elf
            .u32(at + nid_at)
            .ok_or(Error::Truncated("kitaplık NID'i"))?;
        let library = elf
            .u32(at + name_at)
            .and_then(|name| elf.cstr(name))
            .unwrap_or_else(|| format!("lib_{library_nid:08X}"));
        let fn_nids = elf
            .u32(at + fn_nids)
            .ok_or(Error::Truncated("fonksiyon NID tablosu"))?;
        let fn_stubs = elf
            .u32(at + fn_stubs)
            .ok_or(Error::Truncated("fonksiyon stub tablosu"))?;
        let mut imported = Vec::with_capacity(functions.min(1024));
        for index in 0..functions.min(1024) {
            let nid = elf
                .u32(fn_nids.wrapping_add(index as u32 * 4))
                .ok_or(Error::Truncated("fonksiyon NID'i"))?;
            let stub = elf
                .u32(fn_stubs.wrapping_add(index as u32 * 4))
                .ok_or(Error::Truncated("fonksiyon stub'ı"))?;
            imported.push(ImportFunction { nid, stub });
        }
        let mut variable_nids = Vec::with_capacity(variables.min(1024));
        let mut variable_entries = Vec::with_capacity(variables.min(1024));
        let var_nid_table = elf.u32(at + var_nids);
        let var_entry_table = elf.u32(at + var_tables);
        if let (Some(table), Some(entries)) = (var_nid_table, var_entry_table) {
            for index in 0..variables.min(1024) {
                let offset = index as u32 * 4;
                if let (Some(nid), Some(entry)) = (
                    elf.u32(table.wrapping_add(offset)),
                    elf.u32(entries.wrapping_add(offset)),
                ) {
                    variable_nids.push(nid);
                    variable_entries.push(entry);
                }
            }
        }
        imports.push(ImportLibrary {
            library,
            nid: library_nid,
            functions: imported,
            variables: variable_nids,
            variable_entries,
        });
        at = at.wrapping_add(size);
    }
    Ok(imports)
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32> {
    let raw = bytes
        .get(at..at + 4)
        .ok_or(Error::Truncated("modül bilgisi alanı"))?;
    Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}
