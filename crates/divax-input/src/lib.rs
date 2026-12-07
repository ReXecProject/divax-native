//! Gamepads, read natively, for the game and for the launcher's Controls page. Each operating
//! system has its own module: `macos.rs` (Apple's GameController framework), `linux.rs` (the
//! kernel's evdev devices, including Steam Deck), `windows.rs` (desktop: XInput + HID via WinRT
//! `RawGameController`; Xbox One UWP: dedicated `Windows.Gaming.Input.Gamepad`), and `android.rs`
//! (the activity's input events).
//!
//! A controller's face buttons are first put in PlayStation positions:
//! - south → `south` (Cross), east → `east` (Circle), west → `west` (Square), north → `north`
//!   (Triangle).
//!
//! DualSense/DualShock and Xbox controllers report physical south/east/west/north as
//! `buttonA`/`buttonB`/`buttonX`/`buttonY`. Nintendo Switch controllers either do the same
//! (`buttonA`'s symbol is `b.circle`) or report by label (`buttonA` is physically east). That is
//! detected, or forced with the gamepad layout setting.
//!
//! What each positional input then does in the game is the player's binding
//! ([`divax_core::bindings`]).
//!
//! Controllers also vibrate: [`haptics`].

use divax_core::GamepadLayout;
use divax_core::bindings::PadFamily;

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

pub mod haptics;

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
    ]
    .into_iter()
    .filter_map(|(on, name)| on.then_some(name))
    .collect()
}

fn apply_radial_deadzone(x: f32, y: f32, deadzone: f32) -> (f32, f32) {
    let dz = deadzone.clamp(0.0, 0.95);
    let mag = (x * x + y * y).sqrt();
    if mag <= dz || mag == 0.0 {
        return (0.0, 0.0);
    }
    let norm = ((mag - dz) / (1.0 - dz)).min(1.0) / mag;
    ((x * norm).clamp(-1.0, 1.0), (y * norm).clamp(-1.0, 1.0))
}

fn axis_byte(v: f32) -> u8 {
    ((v.clamp(-1.0, 1.0) + 1.0) * 127.5).round() as u8
}

/// The Vita's stick bytes `[lx, ly, rx, ry]` (0x80 centred, y = 0 up) for `raw`.
///
/// L3 / R3 also flick a centred stick, which plays Star notes.
pub fn sticks(raw: &RawGamepad, deadzone: f32) -> [u8; 4] {
    let (lx, ly) = apply_radial_deadzone(raw.lx, raw.ly, deadzone);
    let (rx, ry) = apply_radial_deadzone(raw.rx, raw.ry, deadzone);
    // GameController's +y is up; the Vita's y = 0 is up.
    let mut sticks = [axis_byte(lx), axis_byte(-ly), axis_byte(rx), axis_byte(-ry)];
    if raw.left_stick_btn && sticks[0] == 0x80 && sticks[1] == 0x80 {
        sticks[0] = 0xFF;
    }
    if raw.right_stick_btn && sticks[2] == 0x80 && sticks[3] == 0x80 {
        sticks[2] = 0xFF;
    }
    sticks
}

/// Keep receiving controller input while another app is in front (the game window, or the
/// launcher's own window, may not be the key window). Call once.
pub fn monitor_background() {
    os::monitor_background();
}

/// The controllers connected now, with their state.
pub fn controllers(layout: GamepadLayout) -> Vec<Controller> {
    os::controllers(layout)
}

#[cfg_attr(target_os = "macos", path = "macos.rs")]
#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "android", path = "android.rs")]
#[cfg_attr(windows, path = "windows.rs")]
mod os;

/// Android's controllers come from the activity's input queue: the game window feeds them here.
#[cfg(target_os = "android")]
pub mod android {
    pub use super::os::{AXES, device_name, forget, key, motion, set_touch};
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(raw: RawGamepad, kind: ControllerKind) -> Vec<&'static str> {
        pressed_inputs(&raw, kind)
    }

    #[test]
    fn face_buttons_go_to_playstation_positions() {
        for (vendor, symbol, kind) in [
            (
                Some("DualSense Wireless Controller"),
                None,
                ControllerKind::PlayStation,
            ),
            (
                Some("Steam Deck Controller"),
                None,
                ControllerKind::Xbox,
            ),
            (
                Some("Valve Software Steam Deck"),
                None,
                ControllerKind::Xbox,
            ),
            (
                Some("GameSir G7 SE"),
                None,
                ControllerKind::Xbox,
            ),
            (
                Some("Backbone One"),
                None,
                ControllerKind::Xbox,
            ),
            (
                Some("Razer Kishi"),
                None,
                ControllerKind::Xbox,
            ),
            (
                Some("Google Stadia Controller"),
                None,
                ControllerKind::Xbox,
            ),
            (Some("Xbox Wireless Controller"), None, ControllerKind::Xbox),
            (
                Some("Nintendo Switch Pro Controller"),
                Some("b.circle"),
                ControllerKind::SwitchPositional,
            ),
        ] {
            let k = detect_kind(GamepadLayout::Auto, vendor, symbol);
            assert_eq!(k, kind);
            let south = RawGamepad {
                a: true,
                ..Default::default()
            };
            let north = RawGamepad {
                y: true,
                ..Default::default()
            };
            assert_eq!(held(south, k), ["south"]);
            assert_eq!(held(north, k), ["north"]);
        }
    }

    #[test]
    fn switch_by_label_swaps_ab_and_xy() {
        let k = detect_kind(
            GamepadLayout::Auto,
            Some("Nintendo Switch Pro Controller"),
            Some("a.circle"),
        );
        assert_eq!(k, ControllerKind::SwitchLabelled);
        assert_eq!(
            held(
                RawGamepad {
                    b: true,
                    ..Default::default()
                },
                k
            ),
            ["south"]
        );
        assert_eq!(
            held(
                RawGamepad {
                    a: true,
                    ..Default::default()
                },
                k
            ),
            ["east"]
        );
        assert_eq!(
            held(
                RawGamepad {
                    y: true,
                    ..Default::default()
                },
                k
            ),
            ["west"]
        );
        assert_eq!(
            held(
                RawGamepad {
                    x: true,
                    ..Default::default()
                },
                k
            ),
            ["north"]
        );
        assert_eq!(k.family(), PadFamily::Switch);
    }

    #[test]
    fn forced_layout_triggers_and_sticks() {
        assert_eq!(
            detect_kind(GamepadLayout::Switch, Some("Xbox Controller"), None),
            ControllerKind::SwitchLabelled
        );
        let raw = RawGamepad {
            left_trigger: 0.5,
            right_shoulder: true,
            menu: true,
            lx: -1.0,
            rx: 0.05,
            ry: -0.05,
            ..Default::default()
        };
        assert_eq!(
            held(raw.clone(), ControllerKind::PlayStation),
            ["r1", "l2", "menu"]
        );
        assert_eq!(sticks(&raw, 0.15), [0x00, 0x80, 0x80, 0x80]);
        let up = RawGamepad {
            ly: 1.0,
            ry: -1.0,
            ..Default::default()
        };
        assert_eq!(sticks(&up, 0.15), [0x80, 0x00, 0x80, 0xff]);
        let diagonal = RawGamepad {
            lx: -1.0,
            ly: 1.0,
            ..Default::default()
        };
        assert_eq!(sticks(&diagonal, 0.15), [37, 37, 0x80, 0x80]);
    }
}
