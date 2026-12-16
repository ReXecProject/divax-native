//! iOS GameController + Core Haptics (external controller + Taptic Engine) backend.

#[cfg(target_os = "ios")]
mod imp;
#[cfg(target_os = "ios")]
pub use imp::*;

#[cfg(not(target_os = "ios"))]
pub use stub::*;

#[cfg(not(target_os = "ios"))]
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
