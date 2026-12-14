//! Android controller and vibrator backend for `divax-input`.

#[cfg(target_os = "android")]
mod imp;
#[cfg(target_os = "android")]
pub use imp::*;

#[cfg(not(target_os = "android"))]
pub use stub::*;

#[cfg(not(target_os = "android"))]
mod stub {
    use divax_core::GamepadLayout;
    use divax_input_core::{Controller, Pulse, Target};

    pub const AXES: [usize; 12] = [0, 1, 11, 12, 13, 14, 15, 16, 17, 18, 22, 23];

    pub fn device_name(_device: i32) -> String {
        String::new()
    }

    pub fn forget(_device: i32) {}

    pub fn key(_device: i32, _name: &str, _code: i32, _down: bool) -> bool {
        false
    }

    pub fn motion(_device: i32, _name: &str, _axes: [f32; 12]) {}

    pub fn set_touch(_active: bool) {}

    pub fn monitor_background() {}

    pub fn controllers(_layout: GamepadLayout) -> Vec<Controller> {
        Vec::new()
    }

    pub fn rumble(_target: Target, _pulse: Pulse) -> bool {
        false
    }

    pub fn stop(_target: Target) {}
}
