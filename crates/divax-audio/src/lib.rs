//! Plays 16-bit PCM on the host's sound device: a CoreAudio output unit (HAL) on macOS.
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

/// Samples (not frames) the ring holds: about 0.68 s of 48 kHz stereo.
const CAPACITY: usize = 1 << 15;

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
    channels: usize,
    #[cfg(target_os = "macos")]
    _device: macos::Device,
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
    pub fn report(latency: f64) {
        static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        if last.is_some_and(|l| now.duration_since(l).as_secs_f32() < 2.0) {
            return;
        }
        *last = Some(now);
        eprintln!(
            "[audio] pulls {} × {} frames · short {} ({} frames of silence) · least queued {} · longest gap {} µs · longest mix {} µs · heard after {:.1} ms",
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
        Some(Self {
            #[cfg(target_os = "macos")]
            _device: macos::Device::start(ring.clone(), rate, channels)?,
            #[cfg(not(target_os = "macos"))]
            channels: {
                let _ = rate;
                return None;
            },
            #[cfg(target_os = "macos")]
            channels,
            ring,
        })
    }

    pub fn push(&self, samples: &[i16]) {
        self.ring.push(samples);
        if trace::on() {
            trace::report(self.latency());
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
        while self.queued() > frames {
            let now = std::time::Instant::now();
            if now >= deadline {
                break;
            }
            #[cfg(target_os = "macos")]
            self._device.wait(deadline - now);
            #[cfg(not(target_os = "macos"))]
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// How long a sample pushed now takes to be heard (s): what is queued, plus the device's own
    /// latency, safety offset and one hardware buffer.
    pub fn latency(&self) -> f64 {
        #[cfg(target_os = "macos")]
        let device = macos::device_latency_frames();
        #[cfg(not(target_os = "macos"))]
        let device = 0;
        (self.queued() + device) as f64 / 48_000.0
    }

    /// Frames the device takes per hardware cycle (0 until it has run once).
    pub fn cycle(&self) -> usize {
        #[cfg(target_os = "macos")]
        return self._device.cycle();
        #[cfg(not(target_os = "macos"))]
        0
    }

    /// Left and right volume, 1 for unchanged.
    pub fn set_volume(&self, volume: [f32; 2]) {
        for (slot, v) in self.ring.volume.iter().zip(volume) {
            slot.store(v.to_bits(), Ordering::Relaxed);
        }
    }
}

/// Put the calling thread in the real-time (time-constraint) class, as Core Audio's own threads
/// are: it runs every `period`, needs about `computation` of it, and must be done within
/// `constraint`. Its wake-ups are then on time whatever else the Mac is doing; without this a
/// sleeping thread can wake milliseconds late and the device runs dry (heard as a crackle).
pub fn realtime_thread(
    period: std::time::Duration,
    computation: std::time::Duration,
    constraint: std::time::Duration,
) -> bool {
    #[cfg(target_os = "macos")]
    {
        #[repr(C)]
        struct Timebase {
            numer: u32,
            denom: u32,
        }
        unsafe extern "C" {
            fn mach_timebase_info(info: *mut Timebase) -> i32;
            fn pthread_self() -> usize;
            fn pthread_mach_thread_np(thread: usize) -> u32;
            fn thread_policy_set(thread: u32, flavor: u32, info: *const u32, count: u32) -> i32;
        }
        const THREAD_TIME_CONSTRAINT_POLICY: u32 = 2;
        let mut tb = Timebase { numer: 1, denom: 1 };
        // SAFETY: writes the struct it is given.
        unsafe { mach_timebase_info(&mut tb) };
        let ticks = |d: std::time::Duration| {
            (d.as_nanos() * u128::from(tb.denom.max(1)) / u128::from(tb.numer.max(1))) as u32
        };
        // period, computation, constraint, preemptible
        let policy = [ticks(period), ticks(computation), ticks(constraint), 1];
        // SAFETY: the current thread, a policy of the documented layout.
        unsafe {
            let thread = pthread_mach_thread_np(pthread_self());
            thread_policy_set(thread, THREAD_TIME_CONSTRAINT_POLICY, policy.as_ptr(), 4) == 0
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (period, computation, constraint);
        false
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::Ring;
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[repr(C)]
    struct Format {
        rate: f64,
        id: u32,
        flags: u32,
        bytes_per_packet: u32,
        frames_per_packet: u32,
        bytes_per_frame: u32,
        channels: u32,
        bits: u32,
        reserved: u32,
    }

    #[repr(C)]
    struct Description {
        kind: u32,
        sub_kind: u32,
        manufacturer: u32,
        flags: u32,
        mask: u32,
    }

    #[repr(C)]
    struct AudioBuffer {
        channels: u32,
        size: u32,
        data: *mut c_void,
    }

    #[repr(C)]
    struct BufferList {
        count: u32,
        buffers: [AudioBuffer; 1],
    }

    type Unit = *mut c_void;
    type Render = unsafe extern "C" fn(
        *mut c_void,
        *mut u32,
        *const c_void,
        u32,
        u32,
        *mut BufferList,
    ) -> i32;

    #[repr(C)]
    struct RenderCallback {
        proc_: Render,
        user: *mut c_void,
    }

    #[link(name = "AudioToolbox", kind = "framework")]
    unsafe extern "C" {
        fn AudioComponentFindNext(
            after: *mut c_void,
            description: *const Description,
        ) -> *mut c_void;
        fn AudioComponentInstanceNew(component: *mut c_void, unit: *mut Unit) -> i32;
        fn AudioComponentInstanceDispose(unit: Unit) -> i32;
        fn AudioUnitSetProperty(
            unit: Unit,
            id: u32,
            scope: u32,
            element: u32,
            data: *const c_void,
            size: u32,
        ) -> i32;
        fn AudioUnitInitialize(unit: Unit) -> i32;
        fn AudioUnitUninitialize(unit: Unit) -> i32;
        fn AudioOutputUnitStart(unit: Unit) -> i32;
        fn AudioOutputUnitStop(unit: Unit) -> i32;
    }

    #[repr(C)]
    struct MachTimespec {
        sec: u32,
        nsec: i32,
    }

    unsafe extern "C" {
        static mach_task_self_: u32;
        fn semaphore_create(task: u32, semaphore: *mut u32, policy: i32, value: i32) -> i32;
        fn semaphore_destroy(task: u32, semaphore: u32) -> i32;
        fn semaphore_signal(semaphore: u32) -> i32;
        fn semaphore_timedwait(semaphore: u32, wait: MachTimespec) -> i32;
    }

    #[repr(C)]
    struct PropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectGetPropertyData(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            size: *mut u32,
            data: *mut c_void,
        ) -> i32;
    }

    fn property(object: u32, selector: &[u8; 4], scope: &[u8; 4]) -> Option<u32> {
        let address = PropertyAddress {
            selector: u32::from_be_bytes(*selector),
            scope: u32::from_be_bytes(*scope),
            element: 0,
        };
        let (mut value, mut size) = (0u32, 4u32);
        // SAFETY: a 4-byte property read into a u32.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                &address,
                0,
                std::ptr::null(),
                &mut size,
                (&raw mut value).cast(),
            )
        };
        (status == 0).then_some(value)
    }

    /// The default output device's latency, safety offset and buffer, in frames.
    pub fn device_latency_frames() -> usize {
        const SYSTEM: u32 = 1;
        let Some(device) = property(SYSTEM, b"dOut", b"glob") else {
            return 0;
        };
        [b"ltnc", b"saft", b"fsiz"]
            .iter()
            .filter_map(|p| property(device, p, b"outp"))
            .map(|v| v as usize)
            .sum()
    }

    const PROPERTY_STREAM_FORMAT: u32 = 8;
    const PROPERTY_SET_RENDER_CALLBACK: u32 = 23;
    const SCOPE_INPUT: u32 = 1;

    struct Context {
        ring: Arc<Ring>,
        channels: usize,
        cycle: AtomicUsize,
        /// Signalled after every pull: the producer waits on it for room. A Mach semaphore is
        /// safe to signal from the real-time thread (no lock, no allocation).
        wake: u32,
    }

    pub struct Device {
        unit: Unit,
        context: *mut Context,
    }

    // SAFETY: an output unit may be stopped and disposed from any thread; the context is only
    // freed after that.
    unsafe impl Send for Device {}
    // SAFETY: a shared reference only reads the context's atomics.
    unsafe impl Sync for Device {}

    /// The device's real-time thread: no locks, no allocation.
    unsafe extern "C" fn render(
        user: *mut c_void,
        _flags: *mut u32,
        _time: *const c_void,
        _bus: u32,
        frames: u32,
        data: *mut BufferList,
    ) -> i32 {
        // SAFETY: the unit passes back the context it was given, alive until it is disposed, and
        // a buffer list of the interleaved format set on its input.
        unsafe {
            let context = &*user.cast::<Context>();
            context.cycle.store(frames as usize, Ordering::Relaxed);
            let list = &mut *data;
            let b = &mut list.buffers[0];
            let n = (b.size as usize / 2).min(frames as usize * context.channels);
            let out = std::slice::from_raw_parts_mut(b.data.cast::<i16>(), n);
            context.ring.fill(out, context.channels);
            if context.wake != 0 {
                semaphore_signal(context.wake);
            }
        }
        0
    }

    impl Device {
        pub fn start(ring: Arc<Ring>, rate: u32, channels: usize) -> Option<Self> {
            let frame = 2 * channels as u32;
            let format = Format {
                rate: f64::from(rate),
                id: u32::from_be_bytes(*b"lpcm"),
                flags: 4 | 8, // signed integer, packed (interleaved)
                bytes_per_packet: frame,
                frames_per_packet: 1,
                bytes_per_frame: frame,
                channels: channels as u32,
                bits: 16,
                reserved: 0,
            };
            let description = Description {
                kind: u32::from_be_bytes(*b"auou"),
                sub_kind: u32::from_be_bytes(*b"def "),
                manufacturer: u32::from_be_bytes(*b"appl"),
                flags: 0,
                mask: 0,
            };
            let mut wake = 0;
            // SAFETY: creates a semaphore owned by this task; 0 stays 0 on failure.
            unsafe {
                if semaphore_create(mach_task_self_, &mut wake, 0, 0) != 0 {
                    wake = 0;
                }
            }
            let context = Box::into_raw(Box::new(Context {
                ring,
                channels,
                cycle: AtomicUsize::new(0),
                wake,
            }));
            let mut device = Device {
                unit: null_mut(),
                context,
            };
            // SAFETY: plain calls with live pointers; a failure leaves what `Drop` can free.
            unsafe {
                let component = AudioComponentFindNext(null_mut(), &description);
                if component.is_null()
                    || AudioComponentInstanceNew(component, &mut device.unit) != 0
                {
                    device.unit = null_mut();
                    return None;
                }
                let callback = RenderCallback {
                    proc_: render,
                    user: context.cast(),
                };
                let ok = AudioUnitSetProperty(
                    device.unit,
                    PROPERTY_STREAM_FORMAT,
                    SCOPE_INPUT,
                    0,
                    (&raw const format).cast(),
                    size_of::<Format>() as u32,
                ) == 0
                    && AudioUnitSetProperty(
                        device.unit,
                        PROPERTY_SET_RENDER_CALLBACK,
                        SCOPE_INPUT,
                        0,
                        (&raw const callback).cast(),
                        size_of::<RenderCallback>() as u32,
                    ) == 0
                    && AudioUnitInitialize(device.unit) == 0
                    && AudioOutputUnitStart(device.unit) == 0;
                ok.then_some(device)
            }
        }

        pub fn cycle(&self) -> usize {
            // SAFETY: the context lives as long as the device.
            unsafe { (*self.context).cycle.load(Ordering::Relaxed) }
        }

        /// Wait for the device's next pull, at most `timeout`.
        pub fn wait(&self, timeout: std::time::Duration) {
            // SAFETY: the context lives as long as the device.
            let wake = unsafe { (*self.context).wake };
            if wake == 0 {
                std::thread::sleep(timeout.min(std::time::Duration::from_millis(1)));
                return;
            }
            let wait = MachTimespec {
                sec: timeout.as_secs() as u32,
                nsec: timeout.subsec_nanos() as i32,
            };
            // SAFETY: a live semaphore of this task.
            unsafe { semaphore_timedwait(wake, wait) };
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            // SAFETY: made by `start`; once stopped and disposed the callback no longer runs.
            unsafe {
                if !self.unit.is_null() {
                    AudioOutputUnitStop(self.unit);
                    AudioUnitUninitialize(self.unit);
                    AudioComponentInstanceDispose(self.unit);
                }
                let context = Box::from_raw(self.context);
                if context.wake != 0 {
                    semaphore_destroy(mach_task_self_, context.wake);
                }
            }
        }
    }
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
