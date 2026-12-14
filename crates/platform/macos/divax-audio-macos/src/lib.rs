//! macOS Core Audio output unit backend for `divax-audio`.

use std::sync::Arc;

pub type FillFn = Arc<dyn Fn(&mut [i16], usize) + Send + Sync>;
pub type QueuedFn = Arc<dyn Fn() -> usize + Send + Sync>;

#[cfg(target_os = "macos")]
mod imp;
#[cfg(target_os = "macos")]
pub use imp::*;

#[cfg(not(target_os = "macos"))]
pub use stub::*;

#[cfg(not(target_os = "macos"))]
mod stub {
    use super::{FillFn, QueuedFn};
    use std::time::Duration;

    pub struct Device;

    impl Device {
        pub fn start(
            _fill: FillFn,
            _queued: QueuedFn,
            _rate: u32,
            _channels: usize,
        ) -> Option<Self> {
            None
        }

        pub fn latency_frames(&self) -> usize {
            0
        }

        pub fn cycle(&self) -> usize {
            0
        }

        pub fn wait(&self, _timeout: Duration) {}
    }

    pub fn realtime_thread(
        _period: Duration,
        _computation: Duration,
        _constraint: Duration,
    ) -> bool {
        false
    }
}
