//! macOS: a Core Audio output unit (HAL) whose render callback pulls from the ring, and a Mach
//! semaphore it signals after every pull.

use crate::{FillFn, QueuedFn};
use std::ffi::c_void;
use std::ptr::null_mut;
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
    fill: FillFn,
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
            fill,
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

    /// The default output device's latency, safety offset and buffer, in frames.
    pub fn latency_frames(&self) -> usize {
        device_latency_frames()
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

/// Put the calling thread in the time-constraint class, as Core Audio's own threads are.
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
