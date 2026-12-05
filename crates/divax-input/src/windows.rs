//! Windows: not written yet. No controllers are reported; the keyboard still works.

use crate::Controller;
use divax_core::GamepadLayout;

pub fn monitor_background() {}

pub fn controllers(_layout: GamepadLayout) -> Vec<Controller> {
    Vec::new()
}
