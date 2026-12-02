//! Pure-Rust readers for the containers a PS Vita game arrives in.
//!
//! The pipeline moves data through four layers, outermost first:
//!
//! 1. **PKG** — one AES-128-CTR blob with a plaintext header, an info table and an encrypted file
//!    table (`pkg`). The key for this layer is a fixed package key selected by a revision byte.
//! 2. **PFS** — a protected file system inside the extracted tree: `sce_pfs/files.db` names the
//!    entries, `sce_pfs/unicv.db` carries per-sector integrity values, and the file bytes are
//!    AES-128-CBC per 32 KiB sector. Every key here derives from the title's licence (`pfs`).
//! 3. **SELF** — a signed wrapper around an ELF (`self`), which the analyser needs unwrapped.
//! 4. **SFO** — the small property list that names the title (`sfo`), plus the **RIF** licence that
//!    carries the per-title key (`rif`).
//!
//! M1 implements layers 1, 2 (read + decrypt) and 4. SELF unpacking follows in M2 with the loader,
//! where the ELF it produces is actually consumed.
//!
//! Nothing here ships game content or a per-title key: the package-layer constants are the same
//! publicly documented values the reference implementations use, and the per-title key comes from
//! the licence file the player supplies.

pub mod keys;
pub mod pfs;
pub mod pkg;
pub mod rif;
pub mod self_decrypt;
pub mod self_format;
pub mod sfo;

/// Something a container does not say, or says in a way we refuse to guess about.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("paket başlığı geçersiz: {0}")]
    Pkg(String),

    #[error("dosya sistemi (PFS) geçersiz: {0}")]
    Pfs(String),

    #[error("SFO geçersiz: {0}")]
    Sfo(String),

    #[error("lisans dosyası geçersiz: {0}")]
    Rif(String),
}

impl Error {
    pub(crate) fn io(path: impl AsRef<std::path::Path>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.as_ref().display().to_string(),
            source,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
