//! Linux: ALSA's hardware playback device first (`hw:CARD,DEV`), bypassing every userspace sound
//! server and resampler for the lowest possible latency; falls back to ALSA's `default` device
//! (PipeWire/PulseAudio) when no hardware PCM can be opened.
//!
//! `libasound.so.2` is loaded when the stream opens (`dlopen`), so building DivaX needs no ALSA
//! headers and a machine without it just runs silent. ALSA is written to, not pulled from, so
//! the device's thread is ours: it takes one period from the ring, blocks in `snd_pcm_writei`
//! until the device has room for it, and wakes the producer after every write — the same rhythm
//! as Core Audio's render callback on macOS.

use crate::{FillFn, QueuedFn};
use std::ffi::{CStr, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

type Pcm = *mut c_void;
type Frames = c_ulong;

const STREAM_PLAYBACK: c_int = 0;
const FORMAT_S16_LE: c_int = 2;
const ACCESS_RW_INTERLEAVED: c_int = 3;
/// What the device should hold at most: about four 1 ms hardware periods, short enough for
/// gameplay audio to stay in step with the picture while still absorbing wake-up jitter.
/// `DIVAX_AUDIO_LATENCY_US` overrides it.
const LATENCY_US: c_uint = 4_000;

/// The ALSA calls DivaX makes.
struct Alsa {
    open: unsafe extern "C" fn(*mut Pcm, *const c_char, c_int, c_int) -> c_int,
    set_params: unsafe extern "C" fn(Pcm, c_int, c_int, c_uint, c_uint, c_int, c_uint) -> c_int,
    get_params: unsafe extern "C" fn(Pcm, *mut Frames, *mut Frames) -> c_int,
    writei: unsafe extern "C" fn(Pcm, *const c_void, Frames) -> c_long,
    recover: unsafe extern "C" fn(Pcm, c_int, c_int) -> c_int,
    delay: unsafe extern "C" fn(Pcm, *mut c_long) -> c_int,
    drop_: unsafe extern "C" fn(Pcm) -> c_int,
    close: unsafe extern "C" fn(Pcm) -> c_int,
    strerror: unsafe extern "C" fn(c_int) -> *const c_char,
}

// SAFETY: plain function pointers into a library that stays loaded.
unsafe impl Send for Alsa {}
// SAFETY: as above.
unsafe impl Sync for Alsa {}

fn alsa() -> Option<&'static Alsa> {
    static ALSA: std::sync::OnceLock<Option<Alsa>> = std::sync::OnceLock::new();
    ALSA.get_or_init(|| {
        // SAFETY: dlopen/dlsym with NUL-terminated names; the library is never closed, so the
        // pointers stay valid, and each is cast to the signature ALSA documents.
        unsafe {
            let lib = [c"libasound.so.2", c"libasound.so"]
                .iter()
                .map(|name| libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL))
                .find(|h| !h.is_null())?;
            let sym = |name: &CStr| {
                let p = libc::dlsym(lib, name.as_ptr());
                (!p.is_null()).then_some(p)
            };
            Some(Alsa {
                open: symbol(sym(c"snd_pcm_open")?),
                set_params: symbol(sym(c"snd_pcm_set_params")?),
                get_params: symbol(sym(c"snd_pcm_get_params")?),
                writei: symbol(sym(c"snd_pcm_writei")?),
                recover: symbol(sym(c"snd_pcm_recover")?),
                delay: symbol(sym(c"snd_pcm_delay")?),
                drop_: symbol(sym(c"snd_pcm_drop")?),
                close: symbol(sym(c"snd_pcm_close")?),
                strerror: symbol(sym(c"snd_strerror")?),
            })
        }
    })
    .as_ref()
}

fn error(alsa: &Alsa, code: c_int) -> String {
    // SAFETY: snd_strerror returns a static string for any code.
    unsafe { CStr::from_ptr((alsa.strerror)(code)) }
        .to_string_lossy()
        .into_owned()
}

/// What the device thread and the game's thread share.
struct Shared {
    /// Frames per period: what one write takes (the "hardware cycle").
    cycle: AtomicUsize,
    /// Frames the device holds that have not been heard yet (`snd_pcm_delay`), or -1.
    delay: AtomicIsize,
    stop: AtomicBool,
    /// Bumped after every write; the producer waits on it for room.
    writes: Mutex<u64>,
    wake: Condvar,
}

pub struct Device {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// The PCM handle, moved to the device thread.
struct Handle(Pcm);
// SAFETY: the handle is used by one thread at a time: made here, then only the device thread.
unsafe impl Send for Handle {}

/// Playback devices to try, lowest-level and lowest-latency first. The analog hardware PCM comes
/// before `default` (PipeWire/PulseAudio), and HDMI outputs are skipped unless nothing else exists.
/// `DIVAX_ALSA_DEVICE` / `DIVAX_AUDIO_DEVICE` names one device explicitly.
fn candidates() -> Vec<(String, bool)> {
    for key in ["DIVAX_ALSA_DEVICE", "DIVAX_AUDIO_DEVICE"] {
        if let Ok(name) = std::env::var(key)
            && !name.trim().is_empty()
        {
            let name = name.trim().to_string();
            let hardware = name.starts_with("hw:") || name.starts_with("plughw:");
            return vec![(name, hardware)];
        }
    }
    let mut analog = Vec::new();
    let mut other = Vec::new();
    let mut hdmi = Vec::new();
    if let Ok(text) = std::fs::read_to_string("/proc/asound/pcm") {
        for line in text.lines() {
            // `00-00: ALC233 Analog : ALC233 Analog : playback 1 : capture 1`
            if !line.contains("playback") {
                continue;
            }
            let Some((ids, rest)) = line.split_once(':') else {
                continue;
            };
            let Some((card, dev)) = ids.trim().split_once('-') else {
                continue;
            };
            if card.parse::<u32>().is_err() || dev.parse::<u32>().is_err() {
                continue;
            }
            let name = format!("hw:{},{}", card.trim(), dev.trim());
            let label = rest.to_ascii_lowercase();
            if label.contains("hdmi") || label.contains("displayport") {
                hdmi.push((name, true));
            } else if label.contains("analog")
                || label.contains("speaker")
                || label.contains("headphone")
                || label.contains("line")
            {
                analog.push((name, true));
            } else {
                other.push((name, true));
            }
        }
    }
    // Latency first: the analog hardware PCM (no userspace server, no resampler) is opened
    // directly; `default` (PipeWire/PulseAudio/dmix) is the fallback when the hardware device
    // is unavailable (e.g. held by a sound server), and HDMI last. `DIVAX_ALSA_DEVICE` /
    // `DIVAX_AUDIO_DEVICE` overrides all of this.
    let mut out = Vec::new();
    out.extend(analog);
    out.extend(other);
    out.push(("default".into(), false));
    out.extend(hdmi);
    out
}

fn latency_us() -> c_uint {
    std::env::var("DIVAX_AUDIO_LATENCY_US")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|v| (500..=100_000).contains(v))
        .unwrap_or(LATENCY_US)
}

/// Ask a userspace sound server (when `default` is fallen back to) for a small quantum too.
fn request_soft_low_latency() {
    // SAFETY: called before the ALSA plugin opens its stream; only sets environment strings.
    unsafe {
        if std::env::var_os("PIPEWIRE_LATENCY").is_none() {
            libc::setenv(c"PIPEWIRE_LATENCY".as_ptr(), c"128/48000".as_ptr(), 0);
        }
        if std::env::var_os("PIPEWIRE_ALSA").is_none() {
            libc::setenv(
                c"PIPEWIRE_ALSA".as_ptr(),
                c"{ node.latency=128/48000 alsa.buffer-bytes=2048 }".as_ptr(),
                0,
            );
        }
    }
}

impl Device {
    pub fn start(
        fill: FillFn,
        queued: QueuedFn,
        rate: u32,
        channels: usize,
    ) -> Option<Self> {
        let alsa = alsa()?;
        let latency = latency_us();
        let mut opened = None;
        for (device, hardware) in candidates() {
            if device == "default" {
                request_soft_low_latency();
            }
            let mut pcm: Pcm = std::ptr::null_mut();
            let name = std::ffi::CString::new(device.clone()).ok()?;
            // SAFETY: opens the named playback device into `pcm`.
            let mut status = unsafe { (alsa.open)(&mut pcm, name.as_ptr(), STREAM_PLAYBACK, 0) };
            // A hardware PCM held by a sound server (or a closing previous run) answers
            // EBUSY: give it a moment before falling back to the userspace server path.
            let mut tries = 0;
            while (status < 0 || pcm.is_null()) && status == -16 && hardware && tries < 20 {
                std::thread::sleep(Duration::from_millis(100));
                pcm = std::ptr::null_mut();
                status = unsafe { (alsa.open)(&mut pcm, name.as_ptr(), STREAM_PLAYBACK, 0) };
                tries += 1;
            }
            if status < 0 || pcm.is_null() {
                if std::env::var_os("DIVAX_TRACE_AUDIO").is_some() {
                    eprintln!("[audio] ALSA {device}: {}", error(alsa, status));
                }
                continue;
            }
            // Hardware devices get the exact format (no ALSA resampling); fallbacks may resample.
            // SAFETY: a live handle; on failure it is closed and not used again.
            let status = unsafe {
                (alsa.set_params)(
                    pcm,
                    FORMAT_S16_LE,
                    ACCESS_RW_INTERLEAVED,
                    channels as c_uint,
                    rate,
                    u32::from(!hardware) as c_int,
                    latency,
                )
            };
            let (mut buffer, mut period) = (0, 0);
            if status < 0 || unsafe { (alsa.get_params)(pcm, &mut buffer, &mut period) } < 0 {
                if std::env::var_os("DIVAX_TRACE_AUDIO").is_some() {
                    eprintln!(
                        "[audio] ALSA {device} refused {rate} Hz × {channels}: {}",
                        error(alsa, status)
                    );
                }
                // SAFETY: the open handle was not configured and is not used again.
                unsafe { (alsa.close)(pcm) };
                continue;
            }
            if buffer == 0 || period == 0 {
                unsafe { (alsa.close)(pcm) };
                continue;
            }
            opened = Some((device, pcm, buffer as usize, (period as usize).max(16)));
            break;
        }
        let Some((device, pcm, buffer, period)) = opened else {
            eprintln!("[audio] no sound device could be opened");
            return None;
        };
        if std::env::var_os("DIVAX_TRACE_AUDIO").is_some() {
            eprintln!(
                "[audio] ALSA {device}: {rate} Hz, {channels} channels, period {period}, buffer {buffer} frames"
            );
        }
        let shared = Arc::new(Shared {
            cycle: AtomicUsize::new(period),
            delay: AtomicIsize::new(-1),
            stop: AtomicBool::new(false),
            writes: Mutex::new(0),
            wake: Condvar::new(),
        });
        let handle = Handle(pcm);
        let thread = std::thread::Builder::new()
            .name("divax-audio".into())
            .spawn({
                let shared = shared.clone();
                move || {
                    let handle = handle;
                    if let Some(cpu) = audio_core() {
                        pin_cpu(cpu);
                    }
                    let period_time = Duration::from_secs_f64(period as f64 / f64::from(rate));
                    realtime_thread(period_time, period_time / 4, period_time / 2);
                    run(alsa, handle.0, &fill, &queued, channels, period, rate, &shared);
                }
            })
            .ok()?;
        Some(Self {
            shared,
            thread: Some(thread),
        })
    }

    pub fn latency_frames(&self) -> usize {
        self.shared.delay.load(Ordering::Relaxed).max(0) as usize
    }

    pub fn cycle(&self) -> usize {
        self.shared.cycle.load(Ordering::Relaxed)
    }

    /// Wait for the device's next write, at most `timeout`.
    pub fn wait(&self, timeout: Duration) {
        let writes = self.shared.writes.lock().unwrap_or_else(|e| e.into_inner());
        let seen = *writes;
        let _ = self
            .shared
            .wake
            .wait_timeout_while(writes, timeout, |w| *w == seen);
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The device thread: one period from the ring per write, until stopped.
fn run(
    alsa: &Alsa,
    pcm: Pcm,
    fill: &FillFn,
    queued: &QueuedFn,
    channels: usize,
    period: usize,
    rate: u32,
    shared: &Shared,
) {
    let mut buffer = vec![0i16; period * channels];
    let mut queued_in_device: usize = 0;
    while !shared.stop.load(Ordering::Relaxed) {
        // ALSA (and PipeWire behind it) takes periods in bursts, not one per cycle as Core Audio
        // does, so the mixer can be a little behind when a write comes. While the device still
        // holds more than a period, wait for the mixer rather than fill the gap with silence
        // (heard as a crackle).
        let slack = queued_in_device.saturating_sub(period);
        if slack > 0 && queued() < period * channels {
            let deadline = std::time::Instant::now()
                + Duration::from_micros((slack as u64 * 1_000_000 / u64::from(rate)).min(20_000));
            while queued() < period * channels
                && std::time::Instant::now() < deadline
                && !shared.stop.load(Ordering::Relaxed)
            {
                std::thread::sleep(Duration::from_micros(250));
            }
        }
        fill(&mut buffer, channels);
        let mut at = 0;
        while at < period && !shared.stop.load(Ordering::Relaxed) {
            // SAFETY: `buffer` holds `period` interleaved frames from `at` on.
            let written = unsafe {
                (alsa.writei)(
                    pcm,
                    buffer[at * channels..].as_ptr().cast(),
                    (period - at) as Frames,
                )
            };
            if written < 0 {
                // An underrun (-EPIPE) or a suspend: start again, quietly.
                // SAFETY: a live handle.
                if unsafe { (alsa.recover)(pcm, written as c_int, 1) } < 0 {
                    eprintln!("[audio] the sound device stopped: {}", error(alsa, written as c_int));
                    shared.stop.store(true, Ordering::Relaxed);
                }
                continue;
            }
            at += written as usize;
        }
        let mut delay: c_long = 0;
        // SAFETY: a live handle.
        if unsafe { (alsa.delay)(pcm, &mut delay) } == 0 {
            shared.delay.store(delay as isize, Ordering::Relaxed);
            queued_in_device = delay.max(0) as usize;
        } else {
            queued_in_device = 0;
        }
        *shared.writes.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        shared.wake.notify_all();
    }
    // SAFETY: the handle is not used after this.
    unsafe {
        (alsa.drop_)(pcm);
        (alsa.close)(pcm);
    }
    // Let a waiting producer go.
    *shared.writes.lock().unwrap_or_else(|e| e.into_inner()) += 1;
    shared.wake.notify_all();
}

/// The physical core reserved for audio: the one before the last (the last belongs to the render
/// thread). Mirrors `divax-platform-linux`'s core order so the two never pick different CPUs.
fn audio_core() -> Option<usize> {
    let mut seen: std::collections::BTreeMap<(String, String), usize> =
        std::collections::BTreeMap::new();
    if let Ok(entries) = std::fs::read_dir("/sys/devices/system/cpu") {
        for entry in entries.flatten() {
            let Some(cpu) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.strip_prefix("cpu"))
                .and_then(|n| n.parse::<usize>().ok())
            else {
                continue;
            };
            let topo = entry.path().join("topology");
            let core = std::fs::read_to_string(topo.join("core_id")).unwrap_or_default();
            let pkg =
                std::fs::read_to_string(topo.join("physical_package_id")).unwrap_or_default();
            seen.entry((pkg.trim().to_string(), core.trim().to_string()))
                .and_modify(|cur| *cur = (*cur).min(cpu))
                .or_insert(cpu);
        }
    }
    let mut cores: Vec<usize> = seen.into_values().collect();
    cores.sort_unstable();
    if cores.is_empty() {
        return None;
    }
    Some(if cores.len() >= 2 {
        cores[cores.len() - 2]
    } else {
        cores[0]
    })
}

fn pin_cpu(cpu: usize) {
    // SAFETY: sets only the calling thread's affinity mask (pid 0 = self).
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

/// `SCHED_FIFO` when the system allows it (a real-time limit, or rtkit-style grants), else the
/// highest normal priority this user may take. Linux has no period/constraint hints like macOS,
/// so those are not used.
pub fn realtime_thread(_period: Duration, _computation: Duration, _constraint: Duration) -> bool {
    // SAFETY: sets the calling thread's own scheduling; failures are only reported.
    unsafe {
        let param = libc::sched_param { sched_priority: 10 };
        if libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param) == 0 {
            return true;
        }
        // Not allowed: at least ahead of ordinary threads (works within RLIMIT_NICE).
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, -11);
    }
    false
}

/// A loaded symbol's address as the function pointer type it has.
///
/// # Safety
/// `F` must be the symbol's real signature.
unsafe fn symbol<F: Copy>(p: *mut libc::c_void) -> F {
    assert_eq!(size_of::<F>(), size_of::<*mut libc::c_void>());
    // SAFETY: same size; the caller vouches for the type.
    unsafe { std::mem::transmute_copy(&p) }
}
