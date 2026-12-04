//! Gamepads, read natively (Apple's GameController framework on macOS), for the game and for the
//! launcher's Controls page.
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
    #[cfg(target_os = "macos")]
    macos::monitor_background();
}

/// The controllers connected now, with their state.
pub fn controllers(layout: GamepadLayout) -> Vec<Controller> {
    #[cfg(target_os = "macos")]
    {
        macos::controllers(layout)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = layout;
        Vec::new()
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{Controller, RawGamepad, detect_kind};
    use divax_core::GamepadLayout;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::{AnyClass, AnyObject, Bool, Sel};
    use objc2::{msg_send, sel};
    use std::ffi::{CStr, c_char};

    #[link(name = "GameController", kind = "framework")]
    unsafe extern "C" {}

    /// `target.selector`, if it answers it.
    unsafe fn obj(target: *mut AnyObject, selector: Sel) -> *mut AnyObject {
        if target.is_null() {
            return std::ptr::null_mut();
        }
        let has: Bool = unsafe { msg_send![target, respondsToSelector: selector] };
        if has.as_bool() {
            unsafe { msg_send![target, performSelector: selector] }
        } else {
            std::ptr::null_mut()
        }
    }

    unsafe fn ns_string(s: *mut AnyObject) -> Option<String> {
        if s.is_null() {
            return None;
        }
        let ptr: *const c_char = unsafe { msg_send![s, UTF8String] };
        (!ptr.is_null()).then(|| {
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        })
    }

    unsafe fn pressed(button: *mut AnyObject) -> bool {
        !button.is_null() && {
            let state: Bool = unsafe { msg_send![button, isPressed] };
            state.as_bool()
        }
    }

    unsafe fn value(input: *mut AnyObject) -> f32 {
        if input.is_null() {
            0.0
        } else {
            unsafe { msg_send![input, value] }
        }
    }

    pub fn monitor_background() {
        let Some(class) = AnyClass::get(c"GCController") else {
            return;
        };
        unsafe {
            let has: Bool =
                msg_send![class, respondsToSelector: sel!(setShouldMonitorBackgroundEvents:)];
            if has.as_bool() {
                let _: () = msg_send![class, setShouldMonitorBackgroundEvents: Bool::YES];
            }
        }
    }

    unsafe fn read(controller: *mut AnyObject, layout: GamepadLayout) -> Option<Controller> {
        let gp: *mut AnyObject = unsafe { msg_send![controller, extendedGamepad] };
        if gp.is_null() {
            return None;
        }
        let vendor = unsafe { ns_string(obj(controller, sel!(vendorName))) };
        let a: *mut AnyObject = unsafe { msg_send![gp, buttonA] };
        let a_symbol = unsafe { ns_string(obj(a, sel!(sfSymbolsName))) };
        let kind = detect_kind(layout, vendor.as_deref(), a_symbol.as_deref());
        let dpad = unsafe { obj(gp, sel!(dpad)) };
        let left = unsafe { obj(gp, sel!(leftThumbstick)) };
        let right = unsafe { obj(gp, sel!(rightThumbstick)) };
        let raw = unsafe {
            RawGamepad {
                a: pressed(a),
                b: pressed(obj(gp, sel!(buttonB))),
                x: pressed(obj(gp, sel!(buttonX))),
                y: pressed(obj(gp, sel!(buttonY))),
                up: pressed(obj(dpad, sel!(up))),
                down: pressed(obj(dpad, sel!(down))),
                left: pressed(obj(dpad, sel!(left))),
                right: pressed(obj(dpad, sel!(right))),
                left_shoulder: pressed(obj(gp, sel!(leftShoulder))),
                right_shoulder: pressed(obj(gp, sel!(rightShoulder))),
                left_trigger: value(obj(gp, sel!(leftTrigger))),
                right_trigger: value(obj(gp, sel!(rightTrigger))),
                menu: pressed(obj(gp, sel!(buttonMenu))),
                options: pressed(obj(gp, sel!(buttonOptions))),
                left_stick_btn: pressed(obj(gp, sel!(leftThumbstickButton))),
                right_stick_btn: pressed(obj(gp, sel!(rightThumbstickButton))),
                touchpad_btn: pressed(obj(gp, sel!(touchpadButton))),
                lx: value(obj(left, sel!(xAxis))),
                ly: value(obj(left, sel!(yAxis))),
                rx: value(obj(right, sel!(xAxis))),
                ry: value(obj(right, sel!(yAxis))),
            }
        };
        Some(Controller {
            name: vendor.unwrap_or_else(|| "Controller".into()),
            kind,
            raw,
        })
    }

    pub fn controllers(layout: GamepadLayout) -> Vec<Controller> {
        let Some(class) = AnyClass::get(c"GCController") else {
            return Vec::new();
        };
        autoreleasepool(|_| unsafe {
            let list: *mut AnyObject = msg_send![class, controllers];
            if list.is_null() {
                return Vec::new();
            }
            let count: usize = msg_send![list, count];
            (0..count)
                .filter_map(|i| {
                    let c: *mut AnyObject = msg_send![list, objectAtIndex: i];
                    if c.is_null() { None } else { read(c, layout) }
                })
                .collect()
        })
    }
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
