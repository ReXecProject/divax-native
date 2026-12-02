//! Plays 16-bit PCM on the host's sound device (an AudioToolbox output queue on macOS).
//!
//! The game's audio thread pushes; the device's own thread pulls, and plays silence when there is
//! nothing to pull. [`Output::queued`] is what the game's thread paces itself by.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Queue {
    samples: VecDeque<i16>,
    volume: [f32; 2],
}

/// One playing stream; dropped, it stops.
pub struct Output {
    queue: Arc<Mutex<Queue>>,
    channels: usize,
    #[cfg(target_os = "macos")]
    _device: macos::Device,
}

fn fill(queue: &Mutex<Queue>, out: &mut [i16], channels: usize) {
    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
    let volume = q.volume;
    for frame in out.chunks_exact_mut(channels) {
        for (c, s) in frame.iter_mut().enumerate() {
            let v = q.samples.pop_front().unwrap_or(0);
            *s = (f32::from(v) * volume[c.min(1)]) as i16;
        }
    }
}

impl Output {
    /// A stream of interleaved samples, or `None` without a sound device.
    pub fn open(rate: u32, channels: usize) -> Option<Self> {
        let queue = Arc::new(Mutex::new(Queue {
            samples: VecDeque::new(),
            volume: [1.0; 2],
        }));
        Some(Self {
            #[cfg(target_os = "macos")]
            _device: macos::Device::start(queue.clone(), rate, channels)?,
            #[cfg(not(target_os = "macos"))]
            channels: {
                let _ = rate;
                return None;
            },
            #[cfg(target_os = "macos")]
            channels,
            queue,
        })
    }

    pub fn push(&self, samples: &[i16]) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.samples.extend(samples);
    }

    /// Frames pushed and not yet taken by the device.
    pub fn queued(&self) -> usize {
        let q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.samples.len() / self.channels
    }

    /// Left and right volume, 1 for unchanged.
    pub fn set_volume(&self, volume: [f32; 2]) {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).volume = volume;
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{Queue, fill};
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::{Arc, Mutex};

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

    /// The start of an `AudioQueueBuffer`.
    #[repr(C)]
    struct Buffer {
        capacity: u32,
        data: *mut c_void,
        size: u32,
    }

    type Queued = *mut c_void;
    type Callback = unsafe extern "C" fn(*mut c_void, Queued, *mut Buffer);

    #[link(name = "AudioToolbox", kind = "framework")]
    unsafe extern "C" {
        fn AudioQueueNewOutput(
            format: *const Format,
            callback: Callback,
            user: *mut c_void,
            run_loop: *const c_void,
            mode: *const c_void,
            flags: u32,
            queue: *mut Queued,
        ) -> i32;
        fn AudioQueueAllocateBuffer(queue: Queued, size: u32, buffer: *mut *mut Buffer) -> i32;
        fn AudioQueueEnqueueBuffer(
            queue: Queued,
            buffer: *mut Buffer,
            packets: u32,
            descriptions: *const c_void,
        ) -> i32;
        fn AudioQueueStart(queue: Queued, at: *const c_void) -> i32;
        fn AudioQueueDispose(queue: Queued, immediate: u8) -> i32;
    }

    struct Context {
        queue: Arc<Mutex<Queue>>,
        channels: usize,
    }

    pub struct Device {
        queue: Queued,
        context: *mut Context,
    }

    // SAFETY: audio queues may be disposed from any thread, and the context is only freed then.
    unsafe impl Send for Device {}
    // SAFETY: a shared reference gives access to nothing.
    unsafe impl Sync for Device {}

    /// About 10 ms a buffer, three in flight.
    const BUFFERS: usize = 3;

    unsafe extern "C" fn refill(user: *mut c_void, queue: Queued, buffer: *mut Buffer) {
        // SAFETY: the queue passes back the context it was made with, alive until it is disposed,
        // and a buffer of its own.
        unsafe {
            let context = &*user.cast::<Context>();
            let b = &mut *buffer;
            let out = std::slice::from_raw_parts_mut(b.data.cast::<i16>(), b.capacity as usize / 2);
            fill(&context.queue, out, context.channels);
            b.size = b.capacity;
            AudioQueueEnqueueBuffer(queue, buffer, 0, std::ptr::null());
        }
    }

    impl Device {
        pub fn start(queue: Arc<Mutex<Queue>>, rate: u32, channels: usize) -> Option<Self> {
            let frame = 2 * channels as u32;
            let format = Format {
                rate: f64::from(rate),
                id: u32::from_be_bytes(*b"lpcm"),
                flags: 4 | 8, // signed integer, packed
                bytes_per_packet: frame,
                frames_per_packet: 1,
                bytes_per_frame: frame,
                channels: channels as u32,
                bits: 16,
                reserved: 0,
            };
            let context = Box::into_raw(Box::new(Context { queue, channels }));
            let mut device = Device {
                queue: null_mut(),
                context,
            };
            // SAFETY: plain calls with live pointers; a failure leaves what `Drop` can free.
            unsafe {
                let made = AudioQueueNewOutput(
                    &format,
                    refill,
                    context.cast(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    &mut device.queue,
                );
                if made != 0 {
                    device.queue = null_mut();
                    return None;
                }
                for _ in 0..BUFFERS {
                    let mut buffer = null_mut();
                    // 5 ms per AudioQueue slice (3 x 5 ms = 15 ms ring) for tight audio/input sync.
                    let size = rate / 200 * frame;
                    if AudioQueueAllocateBuffer(device.queue, size, &mut buffer) != 0 {
                        return None;
                    }
                    refill(context.cast(), device.queue, buffer);
                }
                (AudioQueueStart(device.queue, std::ptr::null()) == 0).then_some(device)
            }
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            // SAFETY: made by `start`; an immediate disposal ends the callbacks before it returns.
            unsafe {
                if !self.queue.is_null() {
                    AudioQueueDispose(self.queue, 1);
                }
                drop(Box::from_raw(self.context));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plays_what_there_is_then_silence() {
        let q = Mutex::new(Queue {
            samples: [100, 200, 300, 400].into_iter().collect(),
            volume: [1.0, 0.5],
        });
        let mut out = [7i16; 6];
        fill(&q, &mut out, 2);
        assert_eq!(out, [100, 100, 300, 200, 0, 0]);
    }
}
