//! Package an unencrypted PS Vita application folder (`app0:`) into a `.vpk` archive.
//!
//! A `.vpk` is a plain ZIP file whose root holds the game's application tree (`eboot.bin`,
//! `sce_sys/…`, `rom/…`). This crate writes one with pure Rust only: the standard library and
//! the `zip` crate with its Rust `deflate` backend, so it builds for the Vita
//! (`armv7-sony-vita-newlibeabihf`) as well as for desktop hosts.
//!
//! There is no encryption here: no Sony keys, no SELF/ELF decryption, no external programs.
//! Input must already be the mount's plain files; the one check made is that `eboot.bin` looks
//! like an unencrypted executable (ELF or the console's `SCE\0` container header).

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// What can go wrong while checking or packing a folder.
#[derive(Debug)]
pub enum Error {
    /// A required entry is missing, or the tree cannot be read.
    Io { path: PathBuf, source: io::Error },
    /// `eboot.bin` does not start with an ELF or `SCE\0` header.
    NotExecutable { magic: [u8; 4] },
    /// Writing the archive failed.
    Zip(zip::result::ZipError),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::NotExecutable { magic } => write!(
                f,
                "eboot.bin is encrypted or not an executable (starts with {:02x?}; expected ELF or SCE\\0)",
                magic
            ),
            Self::Zip(e) => write!(f, "writing the .vpk failed: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Zip(e) => Some(e),
            Self::NotExecutable { .. } => None,
        }
    }
}

impl From<zip::result::ZipError> for Error {
    fn from(e: zip::result::ZipError) -> Self {
        Self::Zip(e)
    }
}

/// Extensions already compressed by their own format: stored, not deflated again.
fn stored_extension(name: &str) -> bool {
    matches!(
        name.rsplit('.').next().map(str::to_ascii_lowercase).as_deref(),
        Some("cpk" | "mp4")
    )
}

/// Check that `src` is an unencrypted application folder.
///
/// `eboot.bin` must exist and start with `\x7fELF` or `SCE\0`, and `sce_sys/param.sfo` must
/// exist; anything else is reported before an archive is opened.
pub fn validate_application(src: &Path) -> Result<(), Error> {
    let eboot = src.join("eboot.bin");
    let mut file = File::open(&eboot).map_err(|source| Error::Io {
        path: eboot.clone(),
        source,
    })?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).map_err(|source| Error::Io {
        path: eboot.clone(),
        source,
    })?;
    if magic != *b"\x7fELF" && magic != *b"SCE\0" {
        return Err(Error::NotExecutable { magic });
    }
    let sfo = src.join("sce_sys").join("param.sfo");
    if !sfo.is_file() {
        return Err(Error::Io {
            path: sfo,
            source: io::Error::new(io::ErrorKind::NotFound, "sce_sys/param.sfo is missing"),
        });
    }
    Ok(())
}

/// One file or folder to write, with the archive path it gets.
struct Entry {
    /// Path inside the archive, forward slashes, no leading `./`.
    name: String,
    source: PathBuf,
    directory: bool,
}

/// Walk `src`, in a stable order, without following symbolic links and without leaving `src`.
fn walk(src: &Path, skip: Option<&Path>) -> Result<Vec<Entry>, Error> {
    let mut out = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let directory = src.join(&relative);
        let read = fs::read_dir(&directory).map_err(|source| Error::Io {
            path: directory.clone(),
            source,
        })?;
        let mut children: Vec<_> = read.flatten().collect();
        children.sort_by_key(|entry| entry.file_name());
        // Pushed in reverse so the stack pops them in order.
        let mut dirs = Vec::new();
        for child in children {
            let name = child.file_name();
            let relative_child = relative.join(&name);
            let path = src.join(&relative_child);
            let file_type = child.file_type().map_err(|source| Error::Io {
                path: path.clone(),
                source,
            })?;
            let name = archive_name(&relative_child);
            if Some(path.as_path()) == skip {
                continue;
            }
            if file_type.is_dir() {
                out.push(Entry {
                    name: format!("{name}/"),
                    source: path,
                    directory: true,
                });
                dirs.push(relative_child);
            } else if file_type.is_file() {
                out.push(Entry {
                    name,
                    source: path,
                    directory: false,
                });
            }
            // Symbolic links, sockets and devices are not part of a Vita mount.
        }
        for dir in dirs.into_iter().rev() {
            pending.push(dir);
        }
    }
    // A stable, parent-before-child order, as archivers write it.
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// The ZIP name of a source-relative path: forward slashes, no `..` or drive prefixes.
fn archive_name(relative: &Path) -> String {
    relative
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Pack `src` into a `.vpk` at `dst`.
///
/// `eboot.bin` and `sce_sys/param.sfo` are required and the executable is checked; every file
/// becomes a deflated entry, except already-compressed `.cpk`/`.mp4` files which are stored.
/// Folder entries are kept, and symbolic links are not followed. The output may live inside
/// `src`: it is skipped when walking.
pub fn pack_directory_to_vpk(src: &Path, dst: &Path) -> Result<(), Error> {
    validate_application(src)?;
    let skip = dst.canonicalize().ok();
    let entries = walk(src, skip.as_deref())?;
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| Error::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let file = File::create(dst).map_err(|source| Error::Io {
        path: dst.to_path_buf(),
        source,
    })?;
    let mut archive = ZipWriter::new(file);
    for entry in entries {
        let options = SimpleFileOptions::default()
            .compression_method(if entry.directory || stored_extension(&entry.name) {
                CompressionMethod::Stored
            } else {
                CompressionMethod::Deflated
            })
            .unix_permissions(if entry.directory { 0o755 } else { 0o644 });
        if entry.directory {
            archive.add_directory(entry.name, options)?;
            continue;
        }
        archive.start_file(entry.name, options)?;
        let mut input = File::open(&entry.source).map_err(|source| Error::Io {
            path: entry.source.clone(),
            source,
        })?;
        io::copy(&mut input, &mut archive).map_err(|source| Error::Io {
            path: entry.source.clone(),
            source,
        })?;
    }
    archive.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rexec-vpk-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn application(root: &Path) -> PathBuf {
        let app = root.join("app0");
        fs::create_dir_all(app.join("sce_sys")).unwrap();
        fs::create_dir_all(app.join("rom/sound")).unwrap();
        let mut eboot = File::create(app.join("eboot.bin")).unwrap();
        eboot.write_all(b"\x7fELF").unwrap();
        eboot.write_all(&[0u8; 64]).unwrap();
        fs::write(app.join("sce_sys/param.sfo"), b"\0PSF test sfo").unwrap();
        fs::write(app.join("rom/sound/bgm.at9"), vec![7u8; 1024]).unwrap();
        fs::write(app.join("rom/readme.txt"), b"hello vpk\n").unwrap();
        app
    }

    #[test]
    fn packs_and_reads_back_every_entry() {
        let root = scratch("roundtrip");
        let app = application(&root);
        let vpk = root.join("out/export.vpk");
        pack_directory_to_vpk(&app, &vpk).unwrap();

        let archive = zip::ZipArchive::new(File::open(&vpk).unwrap()).unwrap();
        let names: Vec<String> = archive.file_names().map(str::to_string).collect();
        assert!(names.contains(&"eboot.bin".to_string()), "{names:?}");
        assert!(names.contains(&"sce_sys/param.sfo".to_string()), "{names:?}");
        assert!(names.contains(&"rom/sound/bgm.at9".to_string()), "{names:?}");
        assert!(names.iter().all(|name| !name.contains('\\')), "{names:?}");

        let mut archive = archive;
        let mut text = String::new();
        archive
            .by_name("rom/readme.txt")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "hello vpk\n");
        let mut eboot = Vec::new();
        archive
            .by_name("eboot.bin")
            .unwrap()
            .read_to_end(&mut eboot)
            .unwrap();
        assert_eq!(&eboot[..4], b"\x7fELF");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_an_encrypted_executable_and_missing_parts() {
        let root = scratch("reject");
        let app = application(&root);
        fs::write(app.join("eboot.bin"), b"SCE\0encrypted").unwrap();
        // `SCE\0` is the console's container header, accepted as written.
        assert!(validate_application(&app).is_ok());

        fs::write(app.join("eboot.bin"), b"ENC\0nope").unwrap();
        assert!(matches!(
            validate_application(&app),
            Err(Error::NotExecutable { .. })
        ));

        fs::write(app.join("eboot.bin"), b"\x7fELF").unwrap();
        fs::remove_file(app.join("sce_sys/param.sfo")).unwrap();
        assert!(matches!(validate_application(&app), Err(Error::Io { .. })));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn names_use_forward_slashes() {
        assert_eq!(archive_name(Path::new("rom/sound/bgm.at9")), "rom/sound/bgm.at9");
        assert_eq!(archive_name(Path::new("./sce_sys/param.sfo")), "sce_sys/param.sfo");
    }
}
