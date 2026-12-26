//! Reading ahead for slow storage (SD cards, USB sticks, hard disks).
//!
//! The game reads nearly everything from one 2 GB archive (`rom/data.psarc`) at scattered
//! offsets. On an SSD each read takes well under a millisecond; on an SD card a scattered read
//! costs several, and a screen that needs a few hundred of them stalls. So DivaX learns which
//! parts of the read-only files the game reads, in the order it first needs them
//! ([`note`], in chunks of [`CHUNK`] bytes), keeps that list next to the installed game
//! (`read-profile.txt`, merged over runs), and on the next start a background thread reads those
//! chunks back in that order, so the system's file cache holds them before the game asks.
//!
//! The reader never competes with the game: it runs at the lowest CPU and I/O priority the
//! system has ([`crate::platform::background_thread`]), waits while any game read is in flight
//! and for a moment after, reads at most [`RUN`] bytes at a time, and stops at a budget of the
//! memory the system has free. On a fast disk it is simply done sooner.
//!
//! `DIVAX_PREFETCH=0` turns it off.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// The profile's granularity: large enough to read efficiently, small enough not to drag in
/// much the game does not use.
pub(crate) const CHUNK: u64 = 256 * 1024;
/// The most one background read takes (adjacent chunks are joined up to this).
const HDD_RUN: u64 = 4 << 20;
const SSD_RUN: u64 = 8 << 20;
const NVME_RUN: u64 = 16 << 20;
/// How long the disk must have been free of game reads before an HDD reader takes its turn.
const HDD_QUIET_MS: u64 = 4;
const SSD_QUIET_MS: u64 = 1;
/// The profile file, in the installed game's folder.
const PROFILE: &str = "read-profile.txt";
/// At most this much of the files is read ahead, per storage class.
const HDD_MAX_BUDGET: u64 = 1536 << 20;
const SSD_MAX_BUDGET: u64 = 2048 << 20;
const NVME_MAX_BUDGET: u64 = 3072 << 20;

/// Game reads in flight now.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// When the last game read ended (ms since [`epoch`]).
static LAST_READ_MS: AtomicU64 = AtomicU64::new(0);
/// Windowed burst tracking for eliminating frame-paced stalls on loading screens.
static BURST_WINDOW_MS: AtomicU64 = AtomicU64::new(0);
static BURST_BYTES: AtomicU64 = AtomicU64::new(0);
/// Chunks read ahead, and the game's reads that found their chunk already read ahead.
static PREFETCHED: AtomicU64 = AtomicU64::new(0);
static PROFILE_DIRTY: AtomicBool = AtomicBool::new(false);

fn epoch() -> Instant {
    static E: OnceLock<Instant> = OnceLock::new();
    *E.get_or_init(Instant::now)
}

fn now_ms() -> u64 {
    epoch().elapsed().as_millis() as u64
}

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("DIVAX_PREFETCH").map_or(true, |v| v != "0"))
}

/// One file's chunks, in the order the game first read them.
#[derive(Default)]
struct Track {
    seen: Vec<u64>,
    order: Vec<u32>,
}

impl Track {
    fn add(&mut self, chunk: u32) -> bool {
        let (word, bit) = (chunk as usize / 64, chunk % 64);
        if word >= self.seen.len() {
            self.seen.resize(word + 1, 0);
        }
        if self.seen[word] >> bit & 1 != 0 {
            return false;
        }
        self.seen[word] |= 1 << bit;
        self.order.push(chunk);
        true
    }
}

#[derive(Default)]
struct Profile {
    /// Where the profile is kept; nothing is recorded before [`start`] names it.
    file: Option<PathBuf>,
    /// Guest path ("app0:rom/data.psarc") → its chunks.
    files: HashMap<String, Track>,
}

fn profile() -> MutexGuard<'static, Profile> {
    static P: OnceLock<Mutex<Profile>> = OnceLock::new();
    P.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A game read of a read-only file is starting: the reader holds back until [`read_end`].
pub(crate) fn read_start() {
    ACTIVE.fetch_add(1, Ordering::AcqRel);
}

/// The read [`read_start`] announced is over, having read `bytes` bytes.
pub(crate) fn read_end(bytes: u64) {
    let now = now_ms();
    LAST_READ_MS.store(now, Ordering::Release);
    ACTIVE.fetch_sub(1, Ordering::AcqRel);
    let win = BURST_WINDOW_MS.load(Ordering::Relaxed);
    if now.saturating_sub(win) > 120 {
        BURST_WINDOW_MS.store(now, Ordering::Relaxed);
        BURST_BYTES.store(bytes, Ordering::Release);
    } else {
        BURST_BYTES.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// The game read `len` bytes at `offset` of the read-only file at guest path `path`.
pub(crate) fn note(path: &str, offset: u64, len: u64) {
    if len == 0 || !enabled() {
        return;
    }
    let mut p = profile();
    if p.file.is_none() {
        return;
    }
    let first = offset / CHUNK;
    let last = (offset + len - 1) / CHUNK;
    let track = p.files.entry(path.to_string()).or_default();
    let mut added = false;
    for chunk in first..=last.min(u64::from(u32::MAX)) {
        added |= track.add(chunk as u32);
    }
    if added {
        PROFILE_DIRTY.store(true, Ordering::Release);
    }
}

fn parse(text: &str) -> HashMap<String, Track> {
    let mut files = HashMap::new();
    let mut lines = text.lines();
    // Written with another chunk size: start over.
    if lines.next() != Some(&format!("divax read profile {CHUNK}")[..]) {
        return files;
    }
    for line in lines {
        let Some((path, chunks)) = line.split_once('\t') else {
            continue;
        };
        let track: &mut Track = files.entry(path.to_string()).or_default();
        for c in chunks.split(' ').filter_map(|c| c.parse::<u32>().ok()) {
            track.add(c);
        }
    }
    files
}

fn save(file: &Path) {
    if !PROFILE_DIRTY.swap(false, Ordering::AcqRel) {
        return;
    }
    let text = {
        let p = profile();
        let mut out = format!("divax read profile {CHUNK}\n");
        let mut paths: Vec<_> = p.files.keys().collect();
        paths.sort();
        for path in paths {
            let order = &p.files[path].order;
            out.push_str(path);
            out.push('\t');
            for (i, c) in order.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                out.push_str(&c.to_string());
            }
            out.push('\n');
        }
        out
    };
    let partial = file.with_extension("part");
    if std::fs::write(&partial, text).is_ok() {
        let _ = std::fs::rename(partial, file);
    }
}

/// Start reading ahead what earlier runs read of the device mounted from `root` (`app0:`), and
/// record this run's reads into the profile kept in `root`'s parent folder.
pub(crate) fn start(device: &str, root: &Path) {
    #[cfg(target_os = "macos")]
    crate::platform::raise_nofile_limit();
    if !enabled() {
        return;
    }
    let Some(file) = root.parent().map(|p| p.join(PROFILE)) else {
        return;
    };
    let learned = std::fs::read_to_string(&file)
        .map(|t| parse(&t))
        .unwrap_or_default();
    // The reading order: each file's chunks as first read, files in turn by name (a game has a
    // main archive; the rest are small).
    let mut work: Vec<(PathBuf, Vec<u32>)> = learned
        .iter()
        .filter_map(|(path, track)| {
            let rest = path.strip_prefix(device)?;
            let mut host = root.to_path_buf();
            host.extend(rest.split(['/', '\\']).filter(|p| !p.is_empty() && *p != "."));
            Some((host, track.order.clone()))
        })
        .collect();
    work.sort_by(|a, b| a.0.cmp(&b.0));
    {
        let mut p = profile();
        p.files = learned;
        p.file = Some(file.clone());
    }
    let kind = crate::platform::storage_kind(root);
    eprintln!("[io] storage: {}", kind.as_str());
    let _ = std::thread::Builder::new()
        .name("divax-prefetch".into())
        .spawn(move || run(&file, work, kind));
}

fn budget(kind: crate::platform::StorageKind) -> u64 {
    let free = crate::platform::available_memory().unwrap_or(2 << 30);
    match kind {
        crate::platform::StorageKind::Nvme => (free / 2).min(NVME_MAX_BUDGET),
        crate::platform::StorageKind::Ssd => (free / 2).min(SSD_MAX_BUDGET),
        crate::platform::StorageKind::Hdd => (free / 3).min(HDD_MAX_BUDGET),
    }
}

/// Wait until no game read has been in flight for `quiet_ms`.
fn wait_turn(quiet_ms: u64) {
    if quiet_ms == 0 {
        return;
    }
    loop {
        let idle = ACTIVE.load(Ordering::Acquire) == 0
            && now_ms().saturating_sub(LAST_READ_MS.load(Ordering::Acquire)) >= quiet_ms;
        if idle {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn run(profile_file: &Path, work: Vec<(PathBuf, Vec<u32>)>, kind: crate::platform::StorageKind) {
    use crate::platform::StorageKind;
    if kind == StorageKind::Hdd {
        crate::platform::background_thread();
    }
    let (run_bytes, quiet_ms, workers) = match kind {
        StorageKind::Nvme => (NVME_RUN, 0, 4usize),
        StorageKind::Ssd => (SSD_RUN, SSD_QUIET_MS, 2usize),
        StorageKind::Hdd => (HDD_RUN, HDD_QUIET_MS, 1usize),
    };
    let started = Instant::now();
    let budget = budget(kind);
    let mut planned = 0u64;
    let mut files: Vec<PathBuf> = Vec::new();
    let mut spans: Vec<(usize, u64, u64, usize)> = Vec::new();
    'collect: for (host, order) in &work {
        let Ok(meta) = std::fs::metadata(host) else {
            continue;
        };
        let size = meta.len();
        let file_idx = files.len();
        let mut pushed_any = false;
        let mut i = 0;
        while i < order.len() {
            let first = order[i];
            let mut n = 1;
            while i + n < order.len()
                && order[i + n] == first + n as u32
                && u64::from(n as u32 + 1) * CHUNK <= run_bytes
            {
                n += 1;
            }
            i += n;
            let offset = u64::from(first) * CHUNK;
            if offset >= size {
                continue;
            }
            let len = (n as u64 * CHUNK).min(size - offset);
            if planned + len > budget {
                if pushed_any {
                    files.push(host.clone());
                }
                break 'collect;
            }
            planned += len;
            spans.push((file_idx, offset, len, n));
            pushed_any = true;
        }
        if pushed_any {
            files.push(host.clone());
        }
    }
    let read_total = AtomicU64::new(0);
    let next_idx = AtomicUsize::new(0);
    if !spans.is_empty() {
        let worker_count = workers.min(spans.len());
        let throttle = kind == crate::platform::StorageKind::Hdd;
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    if throttle {
                        crate::platform::background_thread();
                    }
                    let mut buf = Vec::new();
                    let mut current: Option<(usize, File)> = None;
                    loop {
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        let Some((file_idx, offset, len, chunks)) = spans.get(idx) else {
                            break;
                        };
                        let file = match &current {
                            Some((open_idx, f)) if open_idx == file_idx => f,
                            _ => {
                                let Ok(f) = File::open(&files[*file_idx]) else {
                                    continue;
                                };
                                &current.insert((*file_idx, f)).1
                            }
                        };
                        wait_turn(quiet_ms);
                        let advised =
                            crate::platform::advise_file_read(file, *offset, *len, false);
                        let got = if advised {
                            *len
                        } else {
                            if buf.len() < *len as usize {
                                buf.resize(*len as usize, 0);
                            }
                            let mut done = 0usize;
                            while (done as u64) < *len {
                                match crate::platform::read_at(
                                    file,
                                    &mut buf[done..*len as usize],
                                    *offset + done as u64,
                                ) {
                                    Ok(0) | Err(_) => break,
                                    Ok(k) => done += k,
                                }
                            }
                            done as u64
                        };
                        read_total.fetch_add(got, Ordering::Relaxed);
                        PREFETCHED.fetch_add(*chunks as u64, Ordering::Relaxed);
                    }
                });
            }
        });
    }
    let read = read_total.load(Ordering::Relaxed);
    if read > 0 {
        eprintln!(
            "[io] read ahead {} MiB of what earlier runs used, in {:.1} s ({})",
            read >> 20,
            started.elapsed().as_secs_f32(),
            kind.as_str()
        );
    }
    // From now on, keep the profile current (new screens, new songs) without writing it on the
    // game's threads.
    loop {
        std::thread::sleep(Duration::from_secs(15));
        save(profile_file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_keeps_first_read_order_and_reads_back() {
        let mut t = Track::default();
        for c in [5, 1, 5, 2, 70, 1] {
            t.add(c);
        }
        assert_eq!(t.order, [5, 1, 2, 70]);
        let text = format!("divax read profile {CHUNK}\napp0:rom/data.psarc\t9 3 4\n");
        let files = parse(&text);
        assert_eq!(files["app0:rom/data.psarc"].order, [9, 3, 4]);
        assert!(parse("divax read profile 1\nx\t1\n").is_empty());
    }
}
