//! Shared controller state, layout detection, and haptics primitives for `divax-input`
//! and its operating-system backend crates.

use divax_core::GamepadLayout;
use divax_core::bindings::PadFamily;

pub mod touch_controls;

/// How a controller's face buttons map onto PlayStation positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerKind {
    PlayStation,
    Xbox,
    SwitchPositional,
    SwitchLabelled,
}

impl ControllerKind {
    pub fn family(self) -> PadFamily {
        match self {
            Self::PlayStation => PadFamily::PlayStation,
            Self::Xbox => PadFamily::Xbox,
            Self::SwitchPositional | Self::SwitchLabelled => PadFamily::Switch,
        }
    }
}

/// One controller's state, as the framework reports it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawGamepad {
    pub a: bool,
    pub b: bool,
    pub x: bool,
    pub y: bool,
    pub up: bool,
    pub down: bool,
    pub left: bool,
    pub right: bool,
    pub left_shoulder: bool,
    pub right_shoulder: bool,
    pub left_trigger: f32,
    pub right_trigger: f32,
    pub menu: bool,
    pub options: bool,
    pub left_stick_btn: bool,
    pub right_stick_btn: bool,
    pub touchpad_btn: bool,
    /// Rear paddle buttons where the pad has them (Steam Deck L4/L5/R4/R5 grips,
    /// Xbox Elite paddles): left_1/left_2, right_1/right_2 (upper, lower).
    pub paddle_left_1: bool,
    pub paddle_left_2: bool,
    pub paddle_right_1: bool,
    pub paddle_right_2: bool,
    pub lx: f32,
    pub ly: f32,
    pub rx: f32,
    pub ry: f32,
}

/// A connected controller.
#[derive(Debug, Clone)]
pub struct Controller {
    pub name: String,
    pub kind: ControllerKind,
    pub raw: RawGamepad,
    /// Which one it is to the system's backend (stable while it stays connected).
    pub id: u64,
    /// The on-screen controls (Android): vibration comes from the device itself.
    pub touch: bool,
}

/// Both motors' strengths (0–1) for `ms` milliseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pulse {
    pub strong: f32,
    pub weak: f32,
    pub ms: u32,
}

impl Pulse {
    pub fn silent(&self) -> bool {
        (self.strong <= 0.0 && self.weak <= 0.0) || self.ms == 0
    }
}

/// Where a pulse goes: a backend's handle for the controller, or the device itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Target {
    pub id: u64,
    pub touch: bool,
}

/// Which way `layout` says to read a controller called `vendor`.
pub fn detect_kind(
    layout: GamepadLayout,
    vendor: Option<&str>,
    button_a_symbol: Option<&str>,
) -> ControllerKind {
    match layout {
        GamepadLayout::PlayStation => ControllerKind::PlayStation,
        GamepadLayout::Xbox => ControllerKind::Xbox,
        GamepadLayout::Switch => ControllerKind::SwitchLabelled,
        GamepadLayout::Auto => {
            if button_a_symbol.is_some_and(|s| s.eq_ignore_ascii_case("b.circle")) {
                return ControllerKind::SwitchPositional;
            }
            let lower = vendor.unwrap_or_default().to_ascii_lowercase();
            if lower.contains("sony")
                || lower.contains("dualshock")
                || lower.contains("dualsense")
                || lower.contains("playstation")
                || lower.contains("ps4")
                || lower.contains("ps5")
                || lower.contains("ps3")
            {
                ControllerKind::PlayStation
            } else if lower.contains("nintendo")
                || lower.contains("switch")
                || lower.contains("joy-con")
                || lower.contains("pro controller")
            {
                ControllerKind::SwitchLabelled
            } else {
                ControllerKind::Xbox
            }
        }
    }
}

/// A trigger counts as pressed past this much travel.
const TRIGGER: f32 = 0.15;

/// The positional inputs (see [`divax_core::bindings::GAMEPAD_INPUTS`]) held on `raw`.
pub fn pressed_inputs(raw: &RawGamepad, kind: ControllerKind) -> Vec<&'static str> {
    let (south, east, west, north) = match kind {
        ControllerKind::SwitchLabelled => (raw.b, raw.a, raw.y, raw.x),
        _ => (raw.a, raw.b, raw.x, raw.y),
    };
    [
        (south, "south"),
        (east, "east"),
        (west, "west"),
        (north, "north"),
        (raw.up, "dpad-up"),
        (raw.down, "dpad-down"),
        (raw.left, "dpad-left"),
        (raw.right, "dpad-right"),
        (raw.left_shoulder, "l1"),
        (raw.right_shoulder, "r1"),
        (raw.left_trigger > TRIGGER, "l2"),
        (raw.right_trigger > TRIGGER, "r2"),
        (raw.left_stick_btn, "l3"),
        (raw.right_stick_btn, "r3"),
        (raw.menu, "menu"),
        (raw.options, "options"),
        (raw.touchpad_btn, "touchpad"),
        (raw.paddle_left_1, "paddle-left-1"),
        (raw.paddle_left_2, "paddle-left-2"),
        (raw.paddle_right_1, "paddle-right-1"),
        (raw.paddle_right_2, "paddle-right-2"),
    ]
    .into_iter()
    .filter_map(|(on, name)| on.then_some(name))
    .collect()
}
