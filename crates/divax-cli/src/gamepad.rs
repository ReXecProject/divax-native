//! Native gamepad polling and PlayStation positional remapping.
//!
//! All connected controllers are normalized onto PlayStation Vita physical positions:
//! - South  -> Cross    (`0x4000`)
//! - East   -> Circle   (`0x2000`)
//! - West   -> Square   (`0x8000`)
//! - North  -> Triangle (`0x1000`)
//!
//! Sony DualSense/DualShock and Xbox controllers already present physical south/east/west/north
//! on `buttonA`/`buttonB`/`buttonX`/`buttonY` in `GameController.framework`. Nintendo Switch
//! controllers can report either already-positional `sfSymbolsName == "b.circle"` or Nintendo
//! labelled (`buttonA` = physical east), which this module handles automatically or via `--gamepad-layout`.

use divax_boot::devices;
use divax_core::GamepadLayout;

/// Detected or forced controller mapping profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerKind {
    PlayStation,
    Xbox,
    SwitchPositional,
    SwitchLabelled,
}

impl ControllerKind {
    fn label(self) -> &'static str {
        match self {
            Self::PlayStation => "PlayStation düzeni",
            Self::Xbox => "Xbox -> PlayStation konumsal eşlemesi",
            Self::SwitchPositional => "Switch (konumsal) -> PlayStation eşlemesi",
            Self::SwitchLabelled => "Switch (A↔B / X↔Y takaslı) -> PlayStation eşlemesi",
        }
    }
}

/// Snapshot of one controller before PlayStation button remapping.
#[derive(Debug, Clone, Default)]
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

/// Resolve how face buttons of one controller map onto PlayStation physical positions.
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

/// Convert one `RawGamepad` into Vita `SceCtrlData` `(buttons, [lx, ly, rx, ry])`.
pub fn remap(raw: &RawGamepad, kind: ControllerKind, deadzone: f32) -> (u32, [u8; 4]) {
    let (south, east, west, north) = match kind {
        ControllerKind::PlayStation | ControllerKind::Xbox | ControllerKind::SwitchPositional => {
            (raw.a, raw.b, raw.x, raw.y)
        }
        ControllerKind::SwitchLabelled => (raw.b, raw.a, raw.y, raw.x),
    };

    let mut mask = 0u32;
    let flags = [
        (south, "cross"),
        (east, "circle"),
        (west, "square"),
        (north, "triangle"),
        (raw.up, "up"),
        (raw.down, "down"),
        (raw.left, "left"),
        (raw.right, "right"),
        (raw.left_shoulder || raw.left_trigger > 0.15, "l"),
        (raw.right_shoulder || raw.right_trigger > 0.15, "r"),
        (raw.menu, "start"),
        (raw.options, "select"),
    ];
    for (active, name) in flags {
        if active {
            mask |= devices::button(name);
        }
    }

    let (lx, ly) = apply_radial_deadzone(raw.lx, raw.ly, deadzone);
    let (rx, ry) = apply_radial_deadzone(raw.rx, raw.ry, deadzone);
    // GameController Y+ is up, while Vita SceCtrlData Y=0 is up and Y=255 is down.
    let mut sticks = [axis_byte(lx), axis_byte(-ly), axis_byte(rx), axis_byte(-ry)];
    // L3 / R3 clicks also trigger Star / Double-Star (W) stick flicks when sticks are centred.
    if raw.left_stick_btn && sticks[0] == 0x80 && sticks[1] == 0x80 {
        sticks[0] = 0xFF;
    }
    if raw.right_stick_btn && sticks[2] == 0x80 && sticks[3] == 0x80 {
        sticks[2] = 0xFF;
    }
    (mask, sticks)
}

/// Spawn the background controller polling thread when running in windowed mode.
pub fn spawn(layout: GamepadLayout, deadzone: f32) {
    #[cfg(target_os = "macos")]
    macos::spawn(layout, deadzone);
    #[cfg(not(target_os = "macos"))]
    let _ = (layout, deadzone);
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{ControllerKind, RawGamepad, detect_kind, remap};
    use divax_boot::devices;
    use divax_core::GamepadLayout;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::{msg_send, sel};
    use std::ffi::{CStr, c_char};
    use std::time::Duration;

    #[link(name = "GameController", kind = "framework")]
    unsafe extern "C" {}

    unsafe fn obj(target: *mut AnyObject, selector: objc2::runtime::Sel) -> *mut AnyObject {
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
        if ptr.is_null() {
            return None;
        }
        Some(
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned(),
        )
    }

    unsafe fn pressed(btn: *mut AnyObject) -> bool {
        if btn.is_null() {
            return false;
        }
        let state: Bool = unsafe { msg_send![btn, isPressed] };
        state.as_bool()
    }

    unsafe fn value(input: *mut AnyObject) -> f32 {
        if input.is_null() {
            0.0
        } else {
            unsafe { msg_send![input, value] }
        }
    }

    unsafe fn read_controller(
        ctrl: *mut AnyObject,
        layout: GamepadLayout,
        deadzone: f32,
    ) -> Option<(u32, [u8; 4], bool, String, ControllerKind)> {
        let gp: *mut AnyObject = unsafe { msg_send![ctrl, extendedGamepad] };
        if gp.is_null() {
            return None;
        }
        let vendor = unsafe { ns_string(obj(ctrl, sel!(vendorName))) };
        let a_btn: *mut AnyObject = unsafe { msg_send![gp, buttonA] };
        let a_sym = unsafe { ns_string(obj(a_btn, sel!(sfSymbolsName))) };
        let kind = detect_kind(layout, vendor.as_deref(), a_sym.as_deref());

        let dpad: *mut AnyObject = unsafe { msg_send![gp, dpad] };
        let lstick: *mut AnyObject = unsafe { msg_send![gp, leftThumbstick] };
        let rstick: *mut AnyObject = unsafe { msg_send![gp, rightThumbstick] };

        let lx_axis: *mut AnyObject = if lstick.is_null() {
            std::ptr::null_mut()
        } else {
            unsafe { msg_send![lstick, xAxis] }
        };
        let ly_axis: *mut AnyObject = if lstick.is_null() {
            std::ptr::null_mut()
        } else {
            unsafe { msg_send![lstick, yAxis] }
        };
        let rx_axis: *mut AnyObject = if rstick.is_null() {
            std::ptr::null_mut()
        } else {
            unsafe { msg_send![rstick, xAxis] }
        };
        let ry_axis: *mut AnyObject = if rstick.is_null() {
            std::ptr::null_mut()
        } else {
            unsafe { msg_send![rstick, yAxis] }
        };

        let raw = unsafe {
            RawGamepad {
                a: pressed(a_btn),
                b: pressed(msg_send![gp, buttonB]),
                x: pressed(msg_send![gp, buttonX]),
                y: pressed(msg_send![gp, buttonY]),
                up: pressed(if dpad.is_null() {
                    std::ptr::null_mut()
                } else {
                    msg_send![dpad, up]
                }),
                down: pressed(if dpad.is_null() {
                    std::ptr::null_mut()
                } else {
                    msg_send![dpad, down]
                }),
                left: pressed(if dpad.is_null() {
                    std::ptr::null_mut()
                } else {
                    msg_send![dpad, left]
                }),
                right: pressed(if dpad.is_null() {
                    std::ptr::null_mut()
                } else {
                    msg_send![dpad, right]
                }),
                left_shoulder: pressed(msg_send![gp, leftShoulder]),
                right_shoulder: pressed(msg_send![gp, rightShoulder]),
                left_trigger: value(msg_send![gp, leftTrigger]),
                right_trigger: value(msg_send![gp, rightTrigger]),
                menu: pressed(msg_send![gp, buttonMenu]),
                options: pressed(obj(gp, sel!(buttonOptions))),
                left_stick_btn: pressed(obj(gp, sel!(leftThumbstickButton))),
                right_stick_btn: pressed(obj(gp, sel!(rightThumbstickButton))),
                touchpad_btn: pressed(obj(gp, sel!(touchpadButton))),
                lx: value(lx_axis),
                ly: value(ly_axis),
                rx: value(rx_axis),
                ry: value(ry_axis),
            }
        };
        let (buttons, sticks) = remap(&raw, kind, deadzone);
        let name = vendor.unwrap_or_else(|| "Kontrolcü".to_string());
        Some((buttons, sticks, raw.touchpad_btn, name, kind))
    }

    fn stick_magnitude(sticks: [u8; 4]) -> u32 {
        let dlx = (i32::from(sticks[0]) - 0x80).abs();
        let dly = (i32::from(sticks[1]) - 0x80).abs();
        let drx = (i32::from(sticks[2]) - 0x80).abs();
        let dry = (i32::from(sticks[3]) - 0x80).abs();
        (dlx + dly + drx + dry) as u32
    }

    pub fn spawn(layout: GamepadLayout, deadzone: f32) {
        let _ = std::thread::Builder::new()
            .name("divax-gamepad".into())
            .spawn(move || {
                let Some(cls) = AnyClass::get(c"GCController") else {
                    return;
                };
                unsafe {
                    let has: Bool =
                        msg_send![cls, respondsToSelector: sel!(setShouldMonitorBackgroundEvents:)];
                    if has.as_bool() {
                        let _: () = msg_send![cls, setShouldMonitorBackgroundEvents: Bool::YES];
                    }
                }
                let mut had_controller = false;
                let mut prev_touchpad = false;
                let mut last_announced = String::new();
                loop {
                    let active = autoreleasepool(|_| unsafe {
                        let list: *mut AnyObject = msg_send![cls, controllers];
                        if list.is_null() {
                            return false;
                        }
                        let count: usize = msg_send![list, count];
                        let mut buttons = 0u32;
                        let mut sticks = [0x80u8; 4];
                        let mut touchpad = false;
                        let mut best_mag = 0u32;
                        let mut any_extended = false;
                        let mut label = String::new();

                        for i in 0..count {
                            let ctrl: *mut AnyObject = msg_send![list, objectAtIndex: i];
                            if ctrl.is_null() {
                                continue;
                            }
                            if let Some((b, s, tp, name, kind)) =
                                read_controller(ctrl, layout, deadzone)
                            {
                                any_extended = true;
                                buttons |= b;
                                touchpad |= tp;
                                let mag = stick_magnitude(s);
                                if mag > best_mag {
                                    best_mag = mag;
                                    sticks = s;
                                }
                                if label.is_empty() {
                                    label = format!("{name} ({})", kind.label());
                                }
                            }
                        }

                        if any_extended {
                            devices::set_gamepad_state(buttons, sticks);
                            if touchpad != prev_touchpad {
                                devices::set_star_input(true, touchpad);
                                prev_touchpad = touchpad;
                            }
                            if !label.is_empty() && label != last_announced {
                                eprintln!("[gamepad] bağlandı: {label}");
                                last_announced = label;
                            }
                        } else if had_controller {
                            devices::set_gamepad_state(0, [0x80; 4]);
                            if prev_touchpad {
                                devices::set_star_input(false, false);
                                prev_touchpad = false;
                            }
                            last_announced.clear();
                            eprintln!("[gamepad] bağlantı kesildi");
                        }
                        any_extended
                    });

                    had_controller = active;
                    let sleep = if active {
                        Duration::from_millis(1)
                    } else {
                        Duration::from_millis(100)
                    };
                    std::thread::sleep(sleep);
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dualsense_and_xbox_map_face_buttons_positionally_to_playstation() {
        let south_raw = RawGamepad {
            a: true,
            ..Default::default()
        };
        let east_raw = RawGamepad {
            b: true,
            ..Default::default()
        };
        let west_raw = RawGamepad {
            x: true,
            ..Default::default()
        };
        let north_raw = RawGamepad {
            y: true,
            ..Default::default()
        };

        for (vendor, sym, expected_kind) in [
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
            let kind = detect_kind(GamepadLayout::Auto, vendor, sym);
            assert_eq!(kind, expected_kind);
            assert_eq!(remap(&south_raw, kind, 0.15).0, devices::button("cross"));
            assert_eq!(remap(&east_raw, kind, 0.15).0, devices::button("circle"));
            assert_eq!(remap(&west_raw, kind, 0.15).0, devices::button("square"));
            assert_eq!(remap(&north_raw, kind, 0.15).0, devices::button("triangle"));
        }
    }

    #[test]
    fn switch_labelled_swaps_ab_and_xy_onto_playstation_positions() {
        let kind = detect_kind(
            GamepadLayout::Auto,
            Some("Nintendo Switch Pro Controller"),
            Some("a.circle"),
        );
        assert_eq!(kind, ControllerKind::SwitchLabelled);
        // Nintendo B (south) -> Cross; A (east) -> Circle; Y (west) -> Square; X (north) -> Triangle.
        assert_eq!(
            remap(
                &RawGamepad {
                    b: true,
                    ..Default::default()
                },
                kind,
                0.15
            )
            .0,
            devices::button("cross")
        );
        assert_eq!(
            remap(
                &RawGamepad {
                    a: true,
                    ..Default::default()
                },
                kind,
                0.15
            )
            .0,
            devices::button("circle")
        );
        assert_eq!(
            remap(
                &RawGamepad {
                    y: true,
                    ..Default::default()
                },
                kind,
                0.15
            )
            .0,
            devices::button("square")
        );
        assert_eq!(
            remap(
                &RawGamepad {
                    x: true,
                    ..Default::default()
                },
                kind,
                0.15
            )
            .0,
            devices::button("triangle")
        );
    }

    #[test]
    fn explicit_layout_override_and_triggers_and_sticks_work() {
        assert_eq!(
            detect_kind(GamepadLayout::Switch, Some("Xbox Controller"), None),
            ControllerKind::SwitchLabelled
        );
        assert_eq!(
            detect_kind(
                GamepadLayout::PlayStation,
                Some("Switch Pro Controller"),
                None
            ),
            ControllerKind::PlayStation
        );

        let raw = RawGamepad {
            left_trigger: 0.5,
            right_shoulder: true,
            menu: true,
            options: true,
            lx: -1.0,
            ly: 0.0,
            rx: 0.05,
            ry: -0.05, // inside 0.15 radial deadzone -> 0x80
            ..Default::default()
        };
        let (buttons, sticks) = remap(&raw, ControllerKind::PlayStation, 0.15);
        assert_eq!(
            buttons,
            devices::button("l")
                | devices::button("r")
                | devices::button("start")
                | devices::button("select")
        );
        assert_eq!(sticks, [0x00, 0x80, 0x80, 0x80]);

        // GameController +Y (up) maps to Vita 0x00 (up), -Y (down) maps to 0xff (down).
        let (_, up_sticks) = remap(
            &RawGamepad {
                ly: 1.0,
                ry: -1.0,
                ..Default::default()
            },
            ControllerKind::PlayStation,
            0.15,
        );
        assert_eq!(up_sticks, [0x80, 0x00, 0x80, 0xff]);

        // Diagonal (-1, 1) clamps smoothly onto the unit circle (~37, 37) rather than clipping.
        let (_, diag_sticks) = remap(
            &RawGamepad {
                lx: -1.0,
                ly: 1.0,
                ..Default::default()
            },
            ControllerKind::PlayStation,
            0.15,
        );
        assert_eq!(diag_sticks, [37, 37, 0x80, 0x80]);
    }
}
