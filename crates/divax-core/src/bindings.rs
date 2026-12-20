//! Button bindings: which keyboard key and which gamepad input plays each Vita control.
//!
//! The settings keep only what the player changed (`[input.keyboard]`, `[input.gamepad]`, action
//! id → input name); everything else falls back to [`Action::keyboard_default`] and
//! [`Action::gamepad_default`].
//!
//! - Keyboard inputs are named like winit's `KeyCode` (`KeyZ`, `ArrowUp`, `Enter`, …): physical
//!   keys, so a binding stays on the same key whatever the keyboard layout.
//! - Gamepad inputs are named by position (`south`, `east`, `dpad-up`, `l1`, …), after the face
//!   buttons have been put in PlayStation positions (see the gamepad layout setting).

use std::collections::BTreeMap;

/// One thing a binding can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Action {
    /// Stable id, used in the settings file.
    pub id: &'static str,
    /// What the launcher calls it.
    pub label: &'static str,
    pub keyboard_default: &'static str,
    /// `""` when no gamepad input does it by default; `None` when the gamepad has a fixed way
    /// (the left stick moves the left stick).
    pub gamepad_default: Option<&'static str>,
}

const fn action(
    id: &'static str,
    label: &'static str,
    keyboard_default: &'static str,
    gamepad_default: Option<&'static str>,
) -> Action {
    Action {
        id,
        label,
        keyboard_default,
        gamepad_default,
    }
}

/// Every action, in the order the launcher lists them.
pub const ACTIONS: &[Action] = &[
    action("cross", "Cross", "KeyZ", Some("south")),
    action("circle", "Circle", "KeyX", Some("east")),
    action("square", "Square", "KeyA", Some("west")),
    action("triangle", "Triangle", "KeyS", Some("north")),
    action("up", "D-pad up", "ArrowUp", Some("dpad-up")),
    action("down", "D-pad down", "ArrowDown", Some("dpad-down")),
    action("left", "D-pad left", "ArrowLeft", Some("dpad-left")),
    action("right", "D-pad right", "ArrowRight", Some("dpad-right")),
    action("l", "L", "KeyQ", Some("l1")),
    action("r", "R", "KeyW", Some("r1")),
    action("start", "Start", "Enter", Some("menu")),
    action("select", "Select", "Backspace", Some("options")),
    action("star", "Star", "Space", Some("")),
    action("star-double", "Double Star", "ShiftLeft", Some("touchpad")),
    action("stick-up", "Left stick up", "KeyI", None),
    action("stick-down", "Left stick down", "KeyK", None),
    action("stick-left", "Left stick left", "KeyJ", None),
    action("stick-right", "Left stick right", "KeyL", None),
    // Not a game input: it toggles the window, and the game never sees the key.
    action("fullscreen", "Full screen", "F11", None),
];

/// The gamepad inputs a binding can use, by position.
pub const GAMEPAD_INPUTS: &[&str] = &[
    "south",
    "east",
    "west",
    "north",
    "dpad-up",
    "dpad-down",
    "dpad-left",
    "dpad-right",
    "l1",
    "r1",
    "l2",
    "r2",
    "l3",
    "r3",
    "menu",
    "options",
    "touchpad",
    "paddle-left-1",
    "paddle-left-2",
    "paddle-right-1",
    "paddle-right-2",
];

/// Which family a controller belongs to, for naming its buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PadFamily {
    #[default]
    PlayStation,
    Xbox,
    Switch,
}

impl PadFamily {
    pub fn name(self) -> &'static str {
        match self {
            Self::PlayStation => "PlayStation",
            Self::Xbox => "Xbox",
            Self::Switch => "Switch",
        }
    }
}

/// A gamepad input's name on a controller of `family`.
pub fn gamepad_label(input: &str, family: PadFamily) -> String {
    use PadFamily::*;
    let s = match (input, family) {
        ("", _) => "—",
        ("south", PlayStation) => "Cross",
        ("east", PlayStation) => "Circle",
        ("west", PlayStation) => "Square",
        ("north", PlayStation) => "Triangle",
        ("south", Xbox) => "A",
        ("east", Xbox) => "B",
        ("west", Xbox) => "X",
        ("north", Xbox) => "Y",
        // Switch buttons are named by label; south is B (positions, as on PlayStation).
        ("south", Switch) => "B",
        ("east", Switch) => "A",
        ("west", Switch) => "Y",
        ("north", Switch) => "X",
        ("dpad-up", _) => "D-pad up",
        ("dpad-down", _) => "D-pad down",
        ("dpad-left", _) => "D-pad left",
        ("dpad-right", _) => "D-pad right",
        ("l1", PlayStation) => "L1",
        ("r1", PlayStation) => "R1",
        ("l2", PlayStation) => "L2",
        ("r2", PlayStation) => "R2",
        ("l3", PlayStation) => "L3",
        ("r3", PlayStation) => "R3",
        ("l1", Xbox) => "LB",
        ("r1", Xbox) => "RB",
        ("l2", Xbox) => "LT",
        ("r2", Xbox) => "RT",
        ("l3", Xbox) => "Left stick click",
        ("r3", Xbox) => "Right stick click",
        ("l1", Switch) => "L",
        ("r1", Switch) => "R",
        ("l2", Switch) => "ZL",
        ("r2", Switch) => "ZR",
        ("l3", Switch) => "Left stick click",
        ("r3", Switch) => "Right stick click",
        ("menu", PlayStation) => "Options",
        ("options", PlayStation) => "Create / Share",
        ("menu", Xbox) => "Menu",
        ("options", Xbox) => "View",
        ("menu", Switch) => "+",
        ("options", Switch) => "−",
        ("touchpad", _) => "Touchpad",
        ("paddle-left-1", _) => "Left paddle 1",
        ("paddle-left-2", _) => "Left paddle 2",
        ("paddle-right-1", _) => "Right paddle 1",
        ("paddle-right-2", _) => "Right paddle 2",
        (other, _) => other,
    };
    s.to_string()
}

/// A keyboard key's name, as printed on the key.
pub fn key_label(code: &str) -> String {
    if code.is_empty() {
        return "—".into();
    }
    if let Some(c) = code.strip_prefix("Key") {
        return c.to_string();
    }
    if let Some(d) = code.strip_prefix("Digit") {
        return d.to_string();
    }
    if let Some(d) = code.strip_prefix("Numpad") {
        return format!("Keypad {d}");
    }
    match code {
        "ArrowUp" => "↑",
        "ArrowDown" => "↓",
        "ArrowLeft" => "←",
        "ArrowRight" => "→",
        "Enter" => "Return",
        "Backspace" => "Delete",
        "Delete" => "Forward Delete",
        "Space" => "Space",
        "Tab" => "Tab",
        "ShiftLeft" => "Left Shift",
        "ShiftRight" => "Right Shift",
        "ControlLeft" => "Left Control",
        "ControlRight" => "Right Control",
        "AltLeft" => "Left Option",
        "AltRight" => "Right Option",
        "SuperLeft" => "Left Command",
        "SuperRight" => "Right Command",
        "CapsLock" => "Caps Lock",
        "Comma" => ",",
        "Period" => ".",
        "Slash" => "/",
        "Semicolon" => ";",
        "Quote" => "'",
        "BracketLeft" => "[",
        "BracketRight" => "]",
        "Backslash" => "\\",
        "Minus" => "-",
        "Equal" => "=",
        "Backquote" => "`",
        other => other,
    }
    .to_string()
}

/// Keys the game keeps for itself: they cannot be bound.
pub fn key_reserved(code: &str) -> bool {
    // Escape cancels a capture; F11 is the full screen binding's own default.
    matches!(code, "Escape")
}

/// Look up the binding of `action` in `changed`, else its default.
fn binding<'a>(
    changed: &'a BTreeMap<String, String>,
    action: &Action,
    default: &'a str,
) -> &'a str {
    changed.get(action.id).map_or(default, String::as_str)
}

/// The key bound to `action`.
pub fn keyboard_binding<'a>(changed: &'a BTreeMap<String, String>, action: &Action) -> &'a str {
    binding(changed, action, action.keyboard_default)
}

/// The gamepad input bound to `action` (`""` for none; also for keyboard-only actions).
pub fn gamepad_binding<'a>(changed: &'a BTreeMap<String, String>, action: &Action) -> &'a str {
    match action.gamepad_default {
        Some(default) => binding(changed, action, default),
        None => "",
    }
}

/// Bind `input` to `action` in `changed`. An action that had `input` before gets `action`'s old
/// input instead (a swap), so no input does two things and nothing is lost. Entries equal to the
/// default are dropped, so the settings keep only real changes.
pub fn rebind(changed: &mut BTreeMap<String, String>, gamepad: bool, action: &str, input: &str) {
    let get = |changed: &BTreeMap<String, String>, a: &Action| {
        if gamepad {
            gamepad_binding(changed, a).to_string()
        } else {
            keyboard_binding(changed, a).to_string()
        }
    };
    let Some(target) = ACTIONS.iter().find(|a| a.id == action) else {
        return;
    };
    if gamepad && target.gamepad_default.is_none() {
        return;
    }
    let old = get(changed, target);
    let mut next: Vec<(&Action, String)> = vec![(target, input.to_string())];
    for other in ACTIONS {
        if other.id != action
            && !(gamepad && other.gamepad_default.is_none())
            && !input.is_empty()
            && get(changed, other) == input
        {
            next.push((other, old.clone()));
        }
    }
    for (a, value) in next {
        let default = if gamepad {
            a.gamepad_default.unwrap_or("")
        } else {
            a.keyboard_default
        };
        if value == default {
            changed.remove(a.id);
        } else {
            changed.insert(a.id.to_string(), value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_unique() {
        let empty = BTreeMap::new();
        let mut keys: Vec<_> = ACTIONS
            .iter()
            .map(|a| keyboard_binding(&empty, a))
            .collect();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), ACTIONS.len());
        for a in ACTIONS {
            let pad = gamepad_binding(&empty, a);
            assert!(pad.is_empty() || GAMEPAD_INPUTS.contains(&pad), "{pad}");
        }
    }

    #[test]
    fn rebinding_swaps_and_keeps_only_changes() {
        let mut changed = BTreeMap::new();
        rebind(&mut changed, false, "cross", "KeyX");
        let get = |c: &BTreeMap<String, String>, id: &str| {
            keyboard_binding(c, ACTIONS.iter().find(|a| a.id == id).unwrap()).to_string()
        };
        assert_eq!(get(&changed, "cross"), "KeyX");
        assert_eq!(
            get(&changed, "circle"),
            "KeyZ",
            "circle takes cross's old key"
        );
        rebind(&mut changed, false, "cross", "KeyZ");
        assert!(changed.is_empty(), "back to the defaults: {changed:?}");

        rebind(&mut changed, true, "star", "r2");
        assert_eq!(changed.get("star").map(String::as_str), Some("r2"));
        rebind(&mut changed, true, "stick-up", "south");
        assert!(
            !changed.contains_key("stick-up"),
            "the stick has no gamepad binding"
        );
    }

    #[test]
    fn labels() {
        assert_eq!(key_label("KeyZ"), "Z");
        assert_eq!(key_label("Enter"), "Return");
        assert_eq!(gamepad_label("south", PadFamily::Xbox), "A");
        assert_eq!(gamepad_label("south", PadFamily::Switch), "B");
        assert_eq!(gamepad_label("l2", PadFamily::PlayStation), "L2");
    }
}
