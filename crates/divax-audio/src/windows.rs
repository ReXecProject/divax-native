//! Windows: not written yet. There is no sound device, so [`Device::start`] gives none and the
//! game runs silent.

use super::Ring;
use std::sync::Arc;

pub struct Device;

impl Device {
    pub fn start(_ring: Arc<Ring>, _rate: u32, _channels: usize) -> Option<Self> {
        None
    }

    pub fn latency_frames(&self) -> usize {
        0
    }

    pub fn cycle(&self) -> usize {
        0
    }

    pub fn wait(&self, timeout: std::time::Duration) {
        std::thread::sleep(timeout.min(std::time::Duration::from_millis(1)));
    }
}

pub fn realtime_thread(
    _period: std::time::Duration,
    _computation: std::time::Duration,
    _constraint: std::time::Duration,
) -> bool {
    false
}
