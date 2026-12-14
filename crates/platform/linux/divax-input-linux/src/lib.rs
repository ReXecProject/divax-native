//! Linux evdev + force-feedback backend for `divax-input`.

#[cfg(target_os = "linux")]
mod imp;
#[cfg(target_os = "linux")]
pub use imp::*;

#[cfg(not(target_os = "linux"))]
pub use stub::*;

#[cfg(not(target_os = "linux"))]
mod stub {
    use divax_core::GamepadLayout;
    use divax_input_core::{Controller, Pulse, Target};

    pub fn monitor_background() {}

    pub fn controllers(_layout: GamepadLayout) -> Vec<Controller> {
        Vec::new()
    }

    pub fn rumble(_target: Target, _pulse: Pulse) -> bool {
        false
    }

    pub fn stop(_target: Target) {}
}
