//! The game's gamepad thread: reads every connected controller ([`divax_input`]) and plays the
//! player's bindings ([`divax_core::bindings`]) on the Vita's controls.

use divax_boot::devices;
use divax_core::GamepadLayout;
use divax_core::bindings::{self, ACTIONS};
use divax_input::{ControllerKind, RawGamepad};
use std::collections::BTreeMap;

/// What a gamepad input does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    /// A Vita button (its `SceCtrlData` bit).
    Button(u32),
    /// Star (`false`) or Double Star (`true`).
    Star(bool),
}

/// The player's gamepad bindings: positional input → what it does.
#[derive(Debug, Clone, Default)]
pub struct Mapping(Vec<(&'static str, Target)>);

impl Mapping {
    pub fn new(changed: &BTreeMap<String, String>) -> Self {
        let mut pairs = Vec::new();
        for action in ACTIONS {
            let input = bindings::gamepad_binding(changed, action);
            let Some(input) = bindings::GAMEPAD_INPUTS.iter().find(|i| **i == input) else {
                continue;
            };
            let target = match action.id {
                "star" => Target::Star(false),
                "star-double" => Target::Star(true),
                id => match devices::button(id) {
                    0 => continue,
                    bit => Target::Button(bit),
                },
            };
            pairs.push((*input, target));
        }
        Self(pairs)
    }
}

/// One controller's Vita state: buttons, sticks, Star, Double Star.
pub fn remap(
    raw: &RawGamepad,
    kind: ControllerKind,
    deadzone: f32,
    mapping: &Mapping,
) -> (u32, [u8; 4], [bool; 2]) {
    let held = divax_input::pressed_inputs(raw, kind);
    let mut buttons = 0;
    let mut star = [false; 2];
    for (input, target) in &mapping.0 {
        if held.contains(input) {
            match *target {
                Target::Button(bit) => buttons |= bit,
                Target::Star(double) => star[usize::from(double)] = true,
            }
        }
    }
    (buttons, divax_input::sticks(raw, deadzone), star)
}

/// Start the controller thread (windowed runs).
pub fn spawn(layout: GamepadLayout, deadzone: f32, mapping: Mapping) {
    let _ = std::thread::Builder::new()
        .name("divax-gamepad".into())
        .spawn(move || run(layout, deadzone, &mapping));
}

fn stick_magnitude(sticks: [u8; 4]) -> u32 {
    sticks
        .iter()
        .map(|&s| (i32::from(s) - 0x80).unsigned_abs())
        .sum()
}

fn run(layout: GamepadLayout, deadzone: f32, mapping: &Mapping) {
    divax_input::monitor_background();
    let mut had = false;
    let mut star_was = [false; 2];
    let mut announced = String::new();
    loop {
        let pads = divax_input::controllers(layout);
        let mut buttons = 0u32;
        let mut sticks = [0x80u8; 4];
        let mut star = [false; 2];
        let mut strongest = 0;
        for pad in &pads {
            let (b, s, st) = remap(&pad.raw, pad.kind, deadzone, mapping);
            buttons |= b;
            star[0] |= st[0];
            star[1] |= st[1];
            let m = stick_magnitude(s);
            if m > strongest {
                strongest = m;
                sticks = s;
            }
        }
        if !pads.is_empty() || had {
            devices::set_gamepad_state(buttons, sticks);
            for (i, (&now, was)) in star.iter().zip(star_was.iter_mut()).enumerate() {
                if now != *was {
                    devices::set_star_input(i == 1, now);
                    *was = now;
                }
            }
        }
        match pads.first() {
            Some(pad) => {
                let label = format!("{} ({})", pad.name, pad.kind.family().name());
                if label != announced {
                    eprintln!("[gamepad] connected: {label}");
                    announced = label;
                }
            }
            None if had => {
                announced.clear();
                eprintln!("[gamepad] disconnected");
            }
            None => {}
        }
        had = !pads.is_empty();
        // 500 Hz: under half a frame even at 120 FPS, at half the wake-ups of 1 kHz.
        std::thread::sleep(std::time::Duration::from_millis(if had { 2 } else { 100 }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_bindings_play_the_positional_buttons() {
        let mapping = Mapping::new(&BTreeMap::new());
        let raw = RawGamepad {
            a: true,
            right_shoulder: true,
            touchpad_btn: true,
            ..Default::default()
        };
        let (buttons, _, star) = remap(&raw, ControllerKind::Xbox, 0.15, &mapping);
        assert_eq!(buttons, devices::button("cross") | devices::button("r"));
        assert_eq!(star, [false, true]);
    }

    #[test]
    fn rebound_inputs_follow_the_settings() {
        let mut changed = BTreeMap::new();
        bindings::rebind(&mut changed, true, "cross", "east");
        bindings::rebind(&mut changed, true, "star", "r2");
        let mapping = Mapping::new(&changed);
        let east = RawGamepad {
            b: true,
            right_trigger: 1.0,
            ..Default::default()
        };
        let (buttons, _, star) = remap(&east, ControllerKind::PlayStation, 0.15, &mapping);
        assert_eq!(buttons, devices::button("cross"));
        assert_eq!(star, [true, false]);
        let south = RawGamepad {
            a: true,
            ..Default::default()
        };
        let (buttons, ..) = remap(&south, ControllerKind::PlayStation, 0.15, &mapping);
        assert_eq!(
            buttons,
            devices::button("circle"),
            "circle took cross's old input"
        );
    }
}
