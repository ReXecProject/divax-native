//! Android: AAudio (Android 8 and newer), in low-latency mode.
//!
//! `libaaudio.so` is opened when the stream starts (`dlopen`), so nothing is linked against it.
//! AAudio pulls: its data callback runs on the device's own high-priority thread, once per burst,
//! and takes that many frames from the ring, as Core Audio's render callback does on macOS. The
//! buffer is kept at two bursts: short enough to follow the game, long enough not to run dry
//! when one callback is late.
//!
//! When the output changes (headphones in or out, Bluetooth), AAudio stops the stream with an
//! error; a watcher thread opens a new one on the new device.

use crate::{FillFn, QueuedFn};
use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

type Builder = *mut c_void;
type Stream = *mut c_void;
type DataCallback = unsafe extern "C" fn(Stream, *mut c_void, *mut c_void, i32) -> i32;
type ErrorCallback = unsafe extern "C" fn(Stream, *mut c_void, i32);

const OK: i32 = 0;
const FORMAT_PCM_I16: i32 = 1;
const SHARING_MODE_EXCLUSIVE: i32 = 0;
const SHARING_MODE_SHARED: i32 = 1;
const PERFORMANCE_MODE_LOW_LATENCY: i32 = 12;
const USAGE_GAME: i32 = 14;
const CALLBACK_CONTINUE: i32 = 0;

/// The AAudio calls DivaX makes.
struct AAudio {
    create_builder: unsafe extern "C" fn(*mut Builder) -> i32,
    set_format: unsafe extern "C" fn(Builder, i32),
    set_channels: unsafe extern "C" fn(Builder, i32),
    set_rate: unsafe extern "C" fn(Builder, i32),
    set_sharing: unsafe extern "C" fn(Builder, i32),
    set_performance: unsafe extern "C" fn(Builder, i32),
    set_usage: Option<unsafe extern "C" fn(Builder, i32)>,
    set_data_callback: unsafe extern "C" fn(Builder, DataCallback, *mut c_void),
    set_error_callback: unsafe extern "C" fn(Builder, ErrorCallback, *mut c_void),
    open: unsafe extern "C" fn(Builder, *mut Stream) -> i32,
    delete_builder: unsafe extern "C" fn(Builder) -> i32,
    start: unsafe extern "C" fn(Stream) -> i32,
    stop: unsafe extern "C" fn(Stream) -> i32,
    close: unsafe extern "C" fn(Stream) -> i32,
    burst: unsafe extern "C" fn(Stream) -> i32,
    set_buffer: unsafe extern "C" fn(Stream, i32) -> i32,
    rate: unsafe extern "C" fn(Stream) -> i32,
    text: unsafe extern "C" fn(i32) -> *const std::ffi::c_char,
}

// SAFETY: plain function pointers into a library that stays loaded.
unsafe impl Send for AAudio {}
// SAFETY: as above.
unsafe impl Sync for AAudio {}

fn aaudio() -> Option<&'static AAudio> {
    static A: std::sync::OnceLock<Option<AAudio>> = std::sync::OnceLock::new();
    A.get_or_init(|| {
        // SAFETY: dlopen/dlsym with NUL-terminated names; the library is never closed, so the
        // pointers stay valid, and each is cast to the signature the NDK documents.
        unsafe {
            let lib = libc::dlopen(c"libaaudio.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if lib.is_null() {
                return None;
            }
            let sym = |name: &std::ffi::CStr| {
                let p = libc::dlsym(lib, name.as_ptr());
                (!p.is_null()).then_some(p)
            };
            Some(AAudio {
                create_builder: std::mem::transmute(sym(c"AAudio_createStreamBuilder")?),
                set_format: std::mem::transmute(sym(c"AAudioStreamBuilder_setFormat")?),
                set_channels: std::mem::transmute(sym(c"AAudioStreamBuilder_setChannelCount")?),
                set_rate: std::mem::transmute(sym(c"AAudioStreamBuilder_setSampleRate")?),
                set_sharing: std::mem::transmute(sym(c"AAudioStreamBuilder_setSharingMode")?),
                set_performance: std::mem::transmute(sym(c"AAudioStreamBuilder_setPerformanceMode")?),
                // Android 9 and newer.
                set_usage: sym(c"AAudioStreamBuilder_setUsage").map(|p| std::mem::transmute(p)),
                set_data_callback: std::mem::transmute(sym(c"AAudioStreamBuilder_setDataCallback")?),
                set_error_callback: std::mem::transmute(sym(c"AAudioStreamBuilder_setErrorCallback")?),
                open: std::mem::transmute(sym(c"AAudioStreamBuilder_openStream")?),
                delete_builder: std::mem::transmute(sym(c"AAudioStreamBuilder_delete")?),
                start: std::mem::transmute(sym(c"AAudioStream_requestStart")?),
                stop: std::mem::transmute(sym(c"AAudioStream_requestStop")?),
                close: std::mem::transmute(sym(c"AAudioStream_close")?),
                burst: std::mem::transmute(sym(c"AAudioStream_getFramesPerBurst")?),
                set_buffer: std::mem::transmute(sym(c"AAudioStream_setBufferSizeInFrames")?),
                rate: std::mem::transmute(sym(c"AAudioStream_getSampleRate")?),
                text: std::mem::transmute(sym(c"AAudio_convertResultToText")?),
            })
        }
    })
    .as_ref()
}

fn error(a: &AAudio, code: i32) -> String {
    // SAFETY: returns a static string for any code.
    unsafe { std::ffi::CStr::from_ptr((a.text)(code)) }
        .to_string_lossy()
        .into_owned()
}

/// What the device's callback, the watcher and the game's thread share.
struct Shared {
    fill: FillFn,
    channels: usize,
    rate: u32,
    /// Frames per burst: what one callback takes (the "hardware cycle").
    cycle: AtomicUsize,
    /// Frames the stream's buffer holds.
    buffered: AtomicUsize,
    /// The stream stopped with an error (output changed): the watcher reopens it.
    lost: AtomicBool,
    stop: AtomicBool,
    /// Bumped after every callback; the producer waits on it for room.
    pulls: Mutex<u64>,
    wake: Condvar,
}

pub struct Device {
    shared: Arc<Shared>,
    watcher: Option<std::thread::JoinHandle<()>>,
}

/// The open stream, owned by the watcher thread.
struct Open(Stream);
// SAFETY: the stream handle is used by the watcher thread alone after it is made.
unsafe impl Send for Open {}

unsafe extern "C" fn on_data(_s: Stream, user: *mut c_void, data: *mut c_void, frames: i32) -> i32 {
    // SAFETY: `user` is the `Shared` the watcher keeps alive while the stream is open; `data`
    // holds `frames` interleaved 16-bit frames of `channels` samples.
    let shared = unsafe { &*(user as *const Shared) };
    let out = unsafe {
        std::slice::from_raw_parts_mut(data as *mut i16, frames.max(0) as usize * shared.channels)
    };
    (shared.fill)(out, shared.channels);
    if let Ok(mut pulls) = shared.pulls.try_lock() {
        *pulls += 1;
    }
    shared.wake.notify_all();
    CALLBACK_CONTINUE
}

unsafe extern "C" fn on_error(_s: Stream, user: *mut c_void, _code: i32) {
    // SAFETY: as in `on_data`.
    let shared = unsafe { &*(user as *const Shared) };
    shared.lost.store(true, Ordering::Release);
}

/// Open a stream: the fast track first — an exclusive stream runs on the
/// device's MMAP path (no mixer stage, the lowest latency AAudio offers)
/// where the device takes one; where it does not, the shared low-latency
/// stream as before. A refused exclusive attempt is quiet (it is the normal
/// answer on most devices), the shared attempt reports as it always did.
fn open(a: &AAudio, shared: &Arc<Shared>) -> Option<Open> {
    match open_mode(a, shared, SHARING_MODE_EXCLUSIVE, true) {
        Some(s) => {
            eprintln!("[audio] AAudio exclusive stream (fast track)");
            Some(s)
        }
        None => open_mode(a, shared, SHARING_MODE_SHARED, false),
    }
}

fn open_mode(a: &AAudio, shared: &Arc<Shared>, sharing: i32, quiet: bool) -> Option<Open> {
    let mut b: Builder = std::ptr::null_mut();
    // SAFETY: a builder made here and deleted below; the callbacks get a pointer to `shared`,
    // which outlives the stream (the watcher closes the stream before letting it go).
    unsafe {
        let status = (a.create_builder)(&mut b);
        if status != OK || b.is_null() {
            if !quiet {
                eprintln!("[audio] AAudio: {}", error(a, status));
            }
            return None;
        }
        (a.set_format)(b, FORMAT_PCM_I16);
        (a.set_channels)(b, shared.channels as c_int);
        (a.set_rate)(b, shared.rate as c_int);
        (a.set_sharing)(b, sharing);
        (a.set_performance)(b, PERFORMANCE_MODE_LOW_LATENCY);
        if let Some(set_usage) = a.set_usage {
            set_usage(b, USAGE_GAME);
        }
        let user = Arc::as_ptr(shared) as *mut c_void;
        (a.set_data_callback)(b, on_data, user);
        (a.set_error_callback)(b, on_error, user);
        let mut s: Stream = std::ptr::null_mut();
        let status = (a.open)(b, &mut s);
        (a.delete_builder)(b);
        if status != OK || s.is_null() {
            if !quiet {
                eprintln!("[audio] no sound device: {}", error(a, status));
            }
            return None;
        }
        let burst = (a.burst)(s).max(64) as usize;
        let buffered = (a.set_buffer)(s, burst as i32 * 2).max(burst as i32) as usize;
        shared.cycle.store(burst, Ordering::Relaxed);
        shared.buffered.store(buffered, Ordering::Relaxed);
        if std::env::var_os("DIVAX_TRACE_AUDIO").is_some() {
            eprintln!(
                "[audio] AAudio: {} Hz (asked {}), {} channels, burst {burst}, buffer {buffered} frames",
                (a.rate)(s),
                shared.rate,
                shared.channels
            );
        }
        let status = (a.start)(s);
        if status != OK {
            if !quiet {
                eprintln!("[audio] AAudio start: {}", error(a, status));
            }
            (a.close)(s);
            return None;
        }
        Some(Open(s))
    }
}

fn close(a: &AAudio, s: Open) {
    // SAFETY: a stream from `open`, closed once.
    unsafe {
        (a.stop)(s.0);
        (a.close)(s.0);
    }
}

impl Device {
    pub fn start(
        fill: FillFn,
        _queued: QueuedFn,
        rate: u32,
        channels: usize,
    ) -> Option<Self> {
        let a = aaudio()?;
        let shared = Arc::new(Shared {
            fill,
            channels,
            rate,
            cycle: AtomicUsize::new(256),
            buffered: AtomicUsize::new(512),
            lost: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            pulls: Mutex::new(0),
            wake: Condvar::new(),
        });
        let first = open(a, &shared)?;
        let watcher = std::thread::Builder::new()
            .name("divax-audio".into())
            .spawn({
                let shared = shared.clone();
                move || {
                    let mut stream = Some(first);
                    while !shared.stop.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(50));
                        if shared.lost.swap(false, Ordering::AcqRel) {
                            if let Some(s) = stream.take() {
                                close(a, s);
                            }
                            eprintln!("[audio] the output changed: reopening");
                            stream = open(a, &shared);
                        }
                    }
                    if let Some(s) = stream.take() {
                        close(a, s);
                    }
                }
            })
            .ok()?;
        Some(Self {
            shared,
            watcher: Some(watcher),
        })
    }

    pub fn latency_frames(&self) -> usize {
        self.shared.buffered.load(Ordering::Relaxed)
    }

    pub fn cycle(&self) -> usize {
        self.shared.cycle.load(Ordering::Relaxed)
    }

    /// Wait for the device's next pull, at most `timeout`.
    pub fn wait(&self, timeout: Duration) {
        let pulls = self.shared.pulls.lock().unwrap_or_else(|e| e.into_inner());
        let seen = *pulls;
        let _ = self
            .shared
            .wake
            .wait_timeout_while(pulls, timeout, |p| *p == seen);
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.watcher.take() {
            let _ = t.join();
        }
        *self.shared.pulls.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.shared.wake.notify_all();
    }
}

/// AAudio's callback thread already runs at audio priority; DivaX's own mixer thread asks for
/// the highest normal priority an app may take (Android's "urgent audio" nice level).
pub fn realtime_thread(_period: Duration, _computation: Duration, _constraint: Duration) -> bool {
    // SAFETY: changes only the calling thread's nice level.
    unsafe {
        let tid = libc::gettid() as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, -19) == 0
    }
}
