//! Plays 16-bit PCM on the host's sound device. Each operating system has its own backend
//! crate under `crates/platform/<os>/divax-audio-<os>`: Core Audio on macOS, ALSA (which PipeWire
//! and PulseAudio also serve) on Linux, WASAPI on Windows, and AAudio on Android.
//!
//! The game's audio thread pushes into a lock-free single-producer, single-consumer ring. The
//! device's real-time thread pulls exactly what each hardware cycle needs, in its render
//! callback, without taking a lock or allocating. [`Output::queued`] is what the game's thread
//! paces itself by.
//!
//! The previous backend (an AudioQueue of three 5 ms buffers) was refilled late about half the
//! time: the hardware cycle is ~10.7 ms, so the queue ran dry inside AudioToolbox, which is
//! heard as crackle.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

#[cfg(target_os = "macos")]
use divax_audio_macos as os;
#[cfg(target_os = "ios")]
use divax_audio_ios as os;
#[cfg(target_os = "linux")]
use divax_audio_linux as os;
#[cfg(target_os = "android")]
use divax_audio_android as os;
#[cfg(windows)]
use divax_audio_windows as os;

/// Samples (not frames) the ring holds: about 0.68 s of 48 kHz stereo.
const CAPACITY: usize = 1 << 15;

/// The app is in the background: no sample is pushed and waits return at once, so a
/// stopped audio device never stalls the game's sound thread (or leaves a stale ring).
static SUSPENDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Pause the audio output while the app is in the background.
pub fn suspend() {
    SUSPENDED.store(true, Ordering::Release);
    #[cfg(target_os = "ios")]
    os::suspend();
}

/// Resume the audio output when the app returns to the foreground.
pub fn resume() {
    #[cfg(target_os = "ios")]
    os::resume();
    SUSPENDED.store(false, Ordering::Release);
}

fn suspended() -> bool {
    SUSPENDED.load(Ordering::Acquire)
}

/// The single-producer, single-consumer ring between the game and the device.
struct Ring {
    samples: Box<[AtomicU32]>,
    /// Total samples written and read; the difference is what is queued.
    written: AtomicUsize,
    read: AtomicUsize,
    /// Left and right volume, as `f32` bits.
    volume: [AtomicU32; 2],
    /// The last frame played, faded out when the stream runs short so a gap does not click.
    tail: [AtomicU32; 2],
}

impl Ring {
    fn new() -> Self {
        Self {
            samples: (0..CAPACITY).map(|_| AtomicU32::new(0)).collect(),
            written: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            volume: [
                AtomicU32::new(1f32.to_bits()),
                AtomicU32::new(1f32.to_bits()),
            ],
            tail: [AtomicU32::new(0), AtomicU32::new(0)],
        }
    }

    fn queued(&self) -> usize {
        self.written
            .load(Ordering::Acquire)
            .wrapping_sub(self.read.load(Ordering::Acquire))
    }

    /// Producer side. What does not fit is dropped (the game paces itself far below capacity).
    fn push(&self, samples: &[i16]) -> usize {
        let w = self.written.load(Ordering::Relaxed);
        let room = CAPACITY - w.wrapping_sub(self.read.load(Ordering::Acquire));
        let n = samples.len().min(room);
        for (i, s) in samples[..n].iter().enumerate() {
            self.samples[(w + i) % CAPACITY].store(*s as u16 as u32, Ordering::Relaxed);
        }
        self.written.store(w.wrapping_add(n), Ordering::Release);
        n
    }

    /// Consumer side: fill `out` (interleaved), fading out from the last frame where the stream
    /// is short.
    fn fill(&self, out: &mut [i16], channels: usize) {
        let r = self.read.load(Ordering::Relaxed);
        let have = self.written.load(Ordering::Acquire).wrapping_sub(r);
        let wanted = out.len();
        let n = (have / channels * channels).min(wanted);
        if trace::on() {
            trace::pulled(have / channels, wanted / channels);
        }
        let volume = [0, 1].map(|c| f32::from_bits(self.volume[c].load(Ordering::Relaxed)));
        let mut last = [0, 1].map(|c| f32::from_bits(self.tail[c].load(Ordering::Relaxed)));
        for (i, s) in out[..n].iter_mut().enumerate() {
            let v = self.samples[(r + i) % CAPACITY].load(Ordering::Relaxed) as u16 as i16;
            let c = (i % channels).min(1);
            last[c] = f32::from(v) * volume[c];
            *s = last[c] as i16;
        }
        self.read.store(r.wrapping_add(n), Ordering::Release);
        // Short: decay the last frame to silence over ~1 ms instead of dropping to zero at once.
        for (i, s) in out[n..].iter_mut().enumerate() {
            let c = (i % channels).min(1);
            last[c] *= 0.98;
            *s = last[c] as i16;
        }
        for (tail, last) in self.tail.iter().zip(last) {
            tail.store(last.to_bits(), Ordering::Relaxed);
        }
    }
}

/// One playing stream; dropped, it stops.
pub struct Output {
    ring: Arc<Ring>,
    rate: u32,
    channels: usize,
    device: os::Device,
}

/// `DIVAX_TRACE_AUDIO=1`: device pulls that found the stream short (frames faded to silence in
/// the middle of sound), the least queued at a pull, and the longest gap between pulls, reported
/// every two seconds.
pub mod trace {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    pub static PULLS: AtomicU64 = AtomicU64::new(0);
    pub static SHORT: AtomicU64 = AtomicU64::new(0);
    pub static SILENT_FRAMES: AtomicU64 = AtomicU64::new(0);
    pub static LEAST: AtomicUsize = AtomicUsize::new(usize::MAX);
    pub static FRAMES: AtomicUsize = AtomicUsize::new(0);
    pub static GAP_US: AtomicU64 = AtomicU64::new(0);
    /// The longest time the producer took to make one update (µs), as it reports.
    pub static WORK_US: AtomicU64 = AtomicU64::new(0);
    pub fn worked(micros: u64) {
        WORK_US.fetch_max(micros, Ordering::Relaxed);
    }
    static PREVIOUS: AtomicU64 = AtomicU64::new(0);
    pub fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_AUDIO").is_some())
    }
    fn now_us() -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_micros() as u64
    }
    pub fn pulled(queued: usize, wanted: usize) {
        let now = now_us();
        let prev = PREVIOUS.swap(now, Ordering::Relaxed);
        if prev != 0 {
            GAP_US.fetch_max(now - prev, Ordering::Relaxed);
        }
        PULLS.fetch_add(1, Ordering::Relaxed);
        FRAMES.store(wanted, Ordering::Relaxed);
        LEAST.fetch_min(queued, Ordering::Relaxed);
        if queued < wanted {
            SHORT.fetch_add(1, Ordering::Relaxed);
            SILENT_FRAMES.fetch_add((wanted - queued) as u64, Ordering::Relaxed);
        }
    }
    /// Print and reset, at most every two seconds.
    pub fn report(latency: f64, queued: usize, device: usize) {
        static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        if last.is_some_and(|l| now.duration_since(l).as_secs_f32() < 2.0) {
            return;
        }
        *last = Some(now);
        eprintln!(
            "[audio] pulls {} × {} frames · short {} ({} frames of silence) · least queued {} · longest gap {} µs · longest mix {} µs · heard after {:.1} ms (ring {queued} + device {device} frames)",
            PULLS.swap(0, Ordering::Relaxed),
            FRAMES.load(Ordering::Relaxed),
            SHORT.swap(0, Ordering::Relaxed),
            SILENT_FRAMES.swap(0, Ordering::Relaxed),
            LEAST.swap(usize::MAX, Ordering::Relaxed),
            GAP_US.swap(0, Ordering::Relaxed),
            WORK_US.swap(0, Ordering::Relaxed),
            latency * 1000.0,
        );
    }
}

/// `DIVAX_AUDIO_RAW=path`: everything pushed, as raw 16-bit little-endian PCM, for analysis.
fn record(samples: &[i16], channels: usize) {
    use std::io::Write;
    use std::sync::Mutex;
    static FILE: std::sync::OnceLock<Option<Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    let file = FILE.get_or_init(|| {
        let path = std::env::var_os("DIVAX_AUDIO_RAW")?;
        let file = std::fs::File::create(&path).ok()?;
        eprintln!(
            "[audio] raw recording: {channels} channels → {}",
            std::path::Path::new(&path).display()
        );
        Some(Mutex::new(file))
    });
    if let Some(f) = file {
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let _ = f
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_all(&bytes);
    }
}

impl Output {
    /// A stream of interleaved samples, or `None` without a sound device.
    pub fn open(rate: u32, channels: usize) -> Option<Self> {
        let ring = Arc::new(Ring::new());
        let fill: os::FillFn = Arc::new({
            let ring = ring.clone();
            move |out, ch| ring.fill(out, ch)
        });
        let queued: os::QueuedFn = Arc::new({
            let ring = ring.clone();
            move || ring.queued()
        });
        Some(Self {
            device: os::Device::start(fill, queued, rate, channels)?,
            rate: rate.max(1),
            channels,
            ring,
        })
    }

    pub fn push(&self, samples: &[i16]) {
        if suspended() {
            return;
        }
        self.ring.push(samples);
        if trace::on() {
            trace::report(
                self.latency(),
                self.queued(),
                self.device.latency_frames(),
            );
        }
        record(samples, self.channels);
    }

    /// Frames pushed and not yet taken by the device.
    pub fn queued(&self) -> usize {
        self.ring.queued() / self.channels
    }

    /// Block until at most `frames` frames are queued, woken by the device each time it takes
    /// some (no polling, no timer), or until `timeout` passes.
    pub fn wait_until_queued(&self, frames: usize, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        while !suspended() && self.queued() > frames {
            let now = std::time::Instant::now();
            if now >= deadline {
                break;
            }
            self.device.wait(deadline - now);
        }
    }

    /// How long a sample pushed now takes to be heard (s): what is queued, plus the device's own
    /// latency, safety offset and one hardware buffer.
    pub fn latency(&self) -> f64 {
        let device = self.device.latency_frames();
        (self.queued() + device) as f64 / f64::from(self.rate)
    }

    /// Frames the device takes per hardware cycle (0 until it has run once).
    pub fn cycle(&self) -> usize {
        self.device.cycle()
    }

    /// Left and right volume, 1 for unchanged.
    pub fn set_volume(&self, volume: [f32; 2]) {
        for (slot, v) in self.ring.volume.iter().zip(volume) {
            slot.store(v.to_bits(), Ordering::Relaxed);
        }
    }
}

/// Put the calling thread in the real-time class, as the sound device's own threads are: it runs
/// every `period`, needs about `computation` of it, and must be done within `constraint`. Its
/// wake-ups are then on time whatever else the machine is doing; without this a sleeping thread
/// can wake milliseconds late and the device runs dry (heard as a crackle).
pub fn realtime_thread(
    period: std::time::Duration,
    computation: std::time::Duration,
    constraint: std::time::Duration,
) -> bool {
    os::realtime_thread(period, computation, constraint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plays_what_there_is_then_fades_to_silence() {
        let ring = Ring::new();
        ring.volume[1].store(0.5f32.to_bits(), Ordering::Relaxed);
        ring.push(&[100, 200, 300, 400]);
        assert_eq!(ring.queued(), 4);
        let mut out = [7i16; 8];
        ring.fill(&mut out, 2);
        assert_eq!(out[..4], [100, 100, 300, 200]);
        // The short part decays from the last frame, not a jump to zero.
        assert!(out[4] > 250 && out[4] < 300 && out[5] > 150 && out[5] < 200);
        assert_eq!(ring.queued(), 0);
        let mut later = [7i16; 2000];
        ring.fill(&mut later, 2);
        assert_eq!(later[1998..], [0, 0]);
    }

    #[test]
    fn wraps_around_and_never_overfills() {
        let ring = Ring::new();
        let chunk: Vec<i16> = (0..1000).map(|i| i as i16).collect();
        let mut out = vec![0i16; 1000];
        for _ in 0..100 {
            assert_eq!(ring.push(&chunk), 1000);
            ring.fill(&mut out, 2);
            assert_eq!(out, chunk);
        }
        let big = vec![1i16; CAPACITY + 10];
        assert_eq!(ring.push(&big), CAPACITY);
        assert_eq!(ring.queued(), CAPACITY);
    }
}
