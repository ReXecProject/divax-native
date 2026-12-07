//! Loading a PS Vita executable into a link-address image.
//!
//! Three layers, in the order a boot sequence meets them:
//!
//! 1. [`elf`] — the plain ELF32 the SELF unwraps to: program headers, loadable segments, a random
//!    access view of link addresses.
//! 2. [`module`] — the SCE module info block those segments carry: module name, export table
//!    (functions and variables, by NID) and import table (the stubs the loader patches).
//! 3. [`nid`] — the NID database that turns `(library, NID)` into `sceKernelExitProcess`.
//!
//! Nothing here allocates a guest address space or runs code; it is the read side of the loader that
//! `divax-rt` later performs for real. That keeps analysis and tests independent of a running guest.

pub mod elf;
pub mod module;
pub mod nid;
pub mod reloc;

pub use elf::{Elf32, Segment};
pub use module::{Export, ExportKind, ImportFunction, ImportLibrary, ModuleInfo};
pub use nid::NidMap;

/// What can go wrong while loading.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot read the file: {0}")]
    Io(#[from] std::io::Error),
    #[error("not an ELF: {0}")]
    NotElf(&'static str),
    #[error("truncated or broken ELF: {0}")]
    Truncated(&'static str),
    #[error("unexpected format: {0}")]
    Format(String),
}

type Result<T> = std::result::Result<T, Error>;
