//! The shader cache: every shader variant the game has drawn with, kept on disk so the next start
//! compiles them before the first frame instead of in the middle of one.
//!
//! A variant is what a pipeline is built from: the vertex program with its attribute layout, the
//! fragment program with its half-float texture units, the blend state, the surface format and
//! whether there is a depth buffer. `variants.jsonl` holds one per line; the programs themselves
//! (the game's GXP bytes, captured as the game registers them) are in `programs/<hash>.gxp`. A
//! seed list of variants can be added; the ones whose programs are not there yet are skipped.

use crate::raster::Store;
use crate::stream::{Blend, VertexProgram};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// One pipeline's inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Variant {
    pub vertex: VertexProgram,
    pub fragment: u64,
    pub natural: u32,
    pub blend: Option<Blend>,
    pub format: u32,
    pub depth: bool,
    /// GPUs that bake a draw's state into the pipeline (Vulkan without dynamic state, most
    /// phones): the state it was drawn with, `[cull mode, depth compare or u32::MAX, depth
    /// write]`. Such a variant is built with that state; the others are built without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed: Option<[u32; 3]>,
}

impl Variant {
    /// The variant's line: the program's guest address left out, since it differs per run.
    fn line(&self) -> Option<String> {
        let mut v = self.clone();
        v.vertex.gxp = 0;
        serde_json::to_string(&v).ok()
    }
}

pub struct ShaderCache {
    dir: PathBuf,
    known: HashSet<String>,
}

const VARIANTS: &str = "variants.jsonl";

impl ShaderCache {
    pub fn open(dir: &Path) -> Self {
        let known = std::fs::read_to_string(dir.join(VARIANTS))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        Self {
            dir: dir.to_path_buf(),
            known,
        }
    }

    /// Every variant recorded, then `seed`'s that are not, in order and once each.
    pub fn variants(&self, seed: &str) -> Vec<Variant> {
        let recorded = std::fs::read_to_string(self.dir.join(VARIANTS)).unwrap_or_default();
        let mut seen = HashSet::new();
        recorded
            .lines()
            .chain(seed.lines())
            .filter(|l| !l.trim().is_empty() && seen.insert(l.to_string()))
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// The programs on disk.
    pub fn store(&self) -> ProgramFiles {
        ProgramFiles(self.dir.join("programs"))
    }

    /// Keep a variant the renderer has just compiled, with its programs. The files are written
    /// by the background writer ([`write_later`]): on an SD card or a hard disk a write can take
    /// longer than a frame.
    pub fn record(&mut self, variant: &Variant, store: &dyn Store) {
        self.write(variant, Some(store));
    }

    /// Keep a variant whose programs are kept already (one of [`Self::record`]'s with its
    /// draw state).
    pub fn record_state(&mut self, variant: &Variant) {
        self.write(variant, None);
    }

    fn write(&mut self, variant: &Variant, store: Option<&dyn Store>) {
        let Some(line) = variant.line() else { return };
        if !self.known.insert(line.clone()) {
            return;
        }
        let programs: Vec<(u64, Option<Arc<Vec<u8>>>)> = match store {
            Some(store) => [variant.vertex.hash, variant.fragment]
                .into_iter()
                .map(|hash| (hash, store.program(hash)))
                .collect(),
            None => Vec::new(),
        };
        let dir = self.dir.clone();
        write_later(move || {
            let program_dir = dir.join("programs");
            for (hash, bytes) in programs {
                save_program(&program_dir, hash, || bytes);
            }
            let _ = std::fs::create_dir_all(&dir);
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(VARIANTS))
            {
                let _ = writeln!(f, "{line}");
            }
        });
    }
}

/// Write a program's bytes to `dir` unless they are there already.
pub fn save_program(dir: &Path, hash: u64, bytes: impl FnOnce() -> Option<Arc<Vec<u8>>>) {
    let file = dir.join(format!("{hash:016x}.gxp"));
    if file.is_file() {
        return;
    }
    if let Some(bytes) = bytes() {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(file, bytes.as_slice());
    }
}

// ---- the background writer ----------------------------------------------------------------

type Job = Box<dyn FnOnce() + Send>;

fn writer() -> &'static std::sync::Mutex<std::sync::mpsc::Sender<Job>> {
    static W: std::sync::OnceLock<std::sync::Mutex<std::sync::mpsc::Sender<Job>>> =
        std::sync::OnceLock::new();
    W.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::channel::<Job>();
        let _ = std::thread::Builder::new()
            .name("divax-writer".into())
            .spawn(move || {
                for job in receive {
                    job();
                }
            });
        std::sync::Mutex::new(send)
    })
}

/// Run `job` (file writes) on the background writer thread, in the order given, so the thread
/// drawing frames never waits for the disk.
pub fn write_later(job: impl FnOnce() + Send + 'static) {
    let sent = writer()
        .lock()
        .map(|w| w.send(Box::new(job)).map_err(|e| e.0));
    // No writer thread: write here.
    if let Ok(Err(job)) = sent {
        job();
    }
}

/// Wait until everything given to [`write_later`] so far is written (before the program ends).
pub fn flush_writes() {
    let (done, wait) = std::sync::mpsc::channel();
    write_later(move || {
        let _ = done.send(());
    });
    let _ = wait.recv_timeout(std::time::Duration::from_secs(10));
}

/// Programs read from a directory of `<hash>.gxp` files.
pub struct ProgramFiles(PathBuf);

impl Store for ProgramFiles {
    fn program(&self, hash: u64) -> Option<Arc<Vec<u8>>> {
        std::fs::read(self.0.join(format!("{hash:016x}.gxp")))
            .ok()
            .map(Arc::new)
    }
    fn blob(&self, _: u64) -> Option<Arc<Vec<u8>>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{Attribute, StreamLayout};

    struct One(u64, Arc<Vec<u8>>);
    impl Store for One {
        fn program(&self, hash: u64) -> Option<Arc<Vec<u8>>> {
            (hash == self.0).then(|| self.1.clone())
        }
        fn blob(&self, _: u64) -> Option<Arc<Vec<u8>>> {
            None
        }
    }

    #[test]
    fn records_once_and_reads_back_with_the_seed() {
        let dir = std::env::temp_dir().join(format!("divax-shader-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let variant = |gxp, depth| Variant {
            vertex: VertexProgram {
                gxp,
                hash: 7,
                attributes: vec![Attribute {
                    stream: 0,
                    offset: 0,
                    format: 9,
                    components: 3,
                    register: 0,
                }]
                .into(),
                streams: vec![StreamLayout {
                    stride: 12,
                    index_source: 0,
                }]
                .into(),
            },
            fragment: 9,
            natural: 0,
            blend: None,
            format: 0,
            depth,
            fixed: None,
        };
        let store = One(7, Arc::new(vec![1, 2, 3]));
        let mut cache = ShaderCache::open(&dir);
        cache.record(&variant(0x8100_0000, true), &store);
        // The same variant from another run (another guest address) is not added again.
        cache.record(&variant(0x8200_0000, true), &store);
        // Recording writes on a background thread.
        flush_writes();
        let seed = variant(0, false).line().unwrap();
        let again = ShaderCache::open(&dir);
        let all = again.variants(&seed);
        assert_eq!(all.len(), 2);
        assert!(all[0].depth && !all[1].depth);
        assert_eq!(again.store().program(7).as_deref(), Some(&vec![1, 2, 3]));
        // The fragment program was not in the store, so it is not on disk either.
        assert!(again.store().program(9).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
