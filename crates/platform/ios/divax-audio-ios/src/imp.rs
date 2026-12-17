//! iOS: `AVAudioSession` playback setup + `AudioToolbox` `RemoteIO` output unit whose render
//! callback pulls from the ring and signals a Mach semaphore.

use crate::{FillFn, QueuedFn};
use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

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

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {
    static AVAudioSessionCategoryPlayback: *mut AnyObject;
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

const PROPERTY_STREAM_FORMAT: u32 = 8;
const PROPERTY_SET_RENDER_CALLBACK: u32 = 23;
const PROPERTY_ENABLE_IO: u32 = 2003;
const SCOPE_INPUT: u32 = 1;
const SCOPE_OUTPUT: u32 = 2;

/// The rate the game wants; used again when the session is reactivated on resume.
static LAST_RATE: AtomicU32 = AtomicU32::new(48_000);

/// Live RemoteIO units, so a background/foreground cycle can stop and restart every stream.
static UNITS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

fn register_unit(unit: Unit) {
    UNITS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(unit as usize);
}

fn unregister_unit(unit: Unit) {
    let mut units = UNITS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = units.iter().position(|&u| u == unit as usize) {
        units.swap_remove(i);
    }
}

/// Configure `AVAudioSession` for game audio playback with low-latency buffering.
fn configure_audio_session(rate: u32) {
    LAST_RATE.store(rate.max(1), Ordering::Relaxed);
    let Some(cls) = AnyClass::get(c"AVAudioSession") else {
        return;
    };
    // SAFETY: Objective-C runtime messages on the singleton `AVAudioSession`.
    unsafe {
        let session: *mut AnyObject = msg_send![cls, sharedInstance];
        if session.is_null() {
            return;
        }
        let mut err: *mut AnyObject = null_mut();
        if !AVAudioSessionCategoryPlayback.is_null() {
            let _: Bool = msg_send![
                session,
                setCategory: AVAudioSessionCategoryPlayback,
                error: &raw mut err
            ];
        }
        let _: Bool = msg_send![session, setPreferredSampleRate: f64::from(rate), error: &raw mut err];
        let _: Bool = msg_send![session, setPreferredIOBufferDuration: 0.005f64, error: &raw mut err];
        let _: Bool = msg_send![session, setActive: Bool::YES, error: &raw mut err];
        let actual_rate: f64 = msg_send![session, sampleRate];
        let io: f64 = msg_send![session, IOBufferDuration];
        if actual_rate > 0.0 {
            eprintln!(
                "[audio] AVAudioSession {actual_rate:.0} Hz, IO buffer {:.2} ms",
                io * 1000.0
            );
        }
    }
}

/// The app left the foreground: stop every RemoteIO unit and deactivate the session so iOS can
/// suspend the process cleanly. Existing devices stay valid and are restarted by [`resume`].
pub fn suspend() {
    let units: Vec<usize> = UNITS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    // SAFETY: unit pointers belong to live `Device`s (removed from the list on drop).
    unsafe {
        for unit in units {
            AudioOutputUnitStop(unit as Unit);
        }
        if let Some(cls) = AnyClass::get(c"AVAudioSession") {
            let session: *mut AnyObject = msg_send![cls, sharedInstance];
            if !session.is_null() {
                let mut err: *mut AnyObject = null_mut();
                let _: Bool = msg_send![session, setActive: Bool::NO, error: &raw mut err];
            }
        }
    }
}

/// The app came back to the foreground: reactivate the session and restart every live unit.
pub fn resume() {
    configure_audio_session(LAST_RATE.load(Ordering::Relaxed));
    let units: Vec<usize> = UNITS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    // SAFETY: unit pointers belong to live `Device`s (removed from the list on drop).
    unsafe {
        for unit in units {
            AudioOutputUnitStart(unit as Unit);
        }
    }
}

/// Output latency plus one IO buffer reported by `AVAudioSession`, in frames.
pub fn device_latency_frames(rate: u32) -> usize {
    let Some(cls) = AnyClass::get(c"AVAudioSession") else {
        return 0;
    };
    // SAFETY: reads scalar doubles on the singleton `AVAudioSession`.
    unsafe {
        let session: *mut AnyObject = msg_send![cls, sharedInstance];
        if session.is_null() {
            return 0;
        }
        let output: f64 = msg_send![session, outputLatency];
        let io_buf: f64 = msg_send![session, IOBufferDuration];
        ((output + io_buf).max(0.0) * f64::from(rate)).round() as usize
    }
}

struct Context {
    fill: FillFn,
    channels: usize,
    cycle: AtomicUsize,
    wake: u32,
}

pub struct Device {
    unit: Unit,
    context: *mut Context,
    rate: u32,
}

// SAFETY: an output unit may be stopped and disposed from any thread; the context is freed after.
unsafe impl Send for Device {}
// SAFETY: a shared reference only reads atomics and immutable fields.
unsafe impl Sync for Device {}

unsafe extern "C" fn render(
    user: *mut c_void,
    _flags: *mut u32,
    _time: *const c_void,
    _bus: u32,
    frames: u32,
    data: *mut BufferList,
) -> i32 {
    // SAFETY: `user` is `Context` alive until `Drop`; `data` carries the negotiated format buffer.
    unsafe {
        let context = &*user.cast::<Context>();
        context.cycle.store(frames as usize, Ordering::Relaxed);
        let list = &mut *data;
        let b = &mut list.buffers[0];
        let n = (b.size as usize / 2).min(frames as usize * context.channels);
        let out = std::slice::from_raw_parts_mut(b.data.cast::<i16>(), n);
        (context.fill)(out, context.channels);
        if context.wake != 0 {
            semaphore_signal(context.wake);
        }
    }
    0
}

impl Device {
    pub fn start(
        fill: FillFn,
        _queued: QueuedFn,
        rate: u32,
        channels: usize,
    ) -> Option<Self> {
        configure_audio_session(rate);
        let frame = 2 * channels as u32;
        let format = Format {
            rate: f64::from(rate),
            id: u32::from_be_bytes(*b"lpcm"),
            flags: 4 | 8,
            bytes_per_packet: frame,
            frames_per_packet: 1,
            bytes_per_frame: frame,
            channels: channels as u32,
            bits: 16,
            reserved: 0,
        };
        let description = Description {
            kind: u32::from_be_bytes(*b"auou"),
            sub_kind: u32::from_be_bytes(*b"rioc"),
            manufacturer: u32::from_be_bytes(*b"appl"),
            flags: 0,
            mask: 0,
        };
        let mut wake = 0;
        // SAFETY: creates a task-owned Mach semaphore; 0 on failure falls back to timed sleep.
        unsafe {
            if semaphore_create(mach_task_self_, &mut wake, 0, 0) != 0 {
                wake = 0;
            }
        }
        let context = Box::into_raw(Box::new(Context {
            fill,
            channels,
            cycle: AtomicUsize::new(0),
            wake,
        }));
        let mut device = Device {
            unit: null_mut(),
            context,
            rate,
        };
        // SAFETY: AudioToolbox calls with stack pointers valid for the call duration.
        unsafe {
            let component = AudioComponentFindNext(null_mut(), &description);
            if component.is_null()
                || AudioComponentInstanceNew(component, &mut device.unit) != 0
            {
                device.unit = null_mut();
                return None;
            }
            let enable_io = 1u32;
            let _ = AudioUnitSetProperty(
                device.unit,
                PROPERTY_ENABLE_IO,
                SCOPE_OUTPUT,
                0,
                (&raw const enable_io).cast(),
                size_of::<u32>() as u32,
            );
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
            if ok {
                register_unit(device.unit);
                Some(device)
            } else {
                None
            }
        }
    }

    pub fn latency_frames(&self) -> usize {
        device_latency_frames(self.rate)
    }

    pub fn cycle(&self) -> usize {
        // SAFETY: `self.context` lives until `Drop`.
        unsafe { (*self.context).cycle.load(Ordering::Relaxed) }
    }

    pub fn wait(&self, timeout: std::time::Duration) {
        // SAFETY: `self.context` lives until `Drop`.
        let wake = unsafe { (*self.context).wake };
        if wake == 0 {
            std::thread::sleep(timeout.min(std::time::Duration::from_millis(1)));
            return;
        }
        let wait = MachTimespec {
            sec: timeout.as_secs() as u32,
            nsec: timeout.subsec_nanos() as i32,
        };
        // SAFETY: valid task semaphore.
        unsafe { semaphore_timedwait(wake, wait) };
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: stopped and disposed before reclaiming `context`.
        unsafe {
            if !self.unit.is_null() {
                unregister_unit(self.unit);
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

pub fn realtime_thread(
    period: std::time::Duration,
    computation: std::time::Duration,
    constraint: std::time::Duration,
) -> bool {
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
    // SAFETY: writes into `tb`.
    unsafe { mach_timebase_info(&mut tb) };
    let ticks = |d: std::time::Duration| {
        (d.as_nanos() * u128::from(tb.denom.max(1)) / u128::from(tb.numer.max(1))) as u32
    };
    let policy = [ticks(period), ticks(computation), ticks(constraint), 1];
    // SAFETY: current thread time-constraint scheduling.
    unsafe {
        let thread = pthread_mach_thread_np(pthread_self());
        thread_policy_set(thread, THREAD_TIME_CONSTRAINT_POLICY, policy.as_ptr(), 4) == 0
    }
}
