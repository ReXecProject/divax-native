//! Dedicated Xbox One controller binding profile (`xbone`).
//!
//! Keeps Xbox One hardware controls independent from generic desktop/PlayStation defaults so Xbox
//! triggers (`LT` / `RT`) map directly to Star / Double Star instead of a non-existent PlayStation
//! touchpad, and Xbox `B` acts strictly as in-game Vita Circle (`east`).

use std::collections::BTreeMap;

/// Default Xbox One (`Windows.Gaming.Input.Gamepad`) action → positional input bindings:
/// - `A` (`south`) -> Cross (Confirm)
/// - `B` (`east`) -> Circle (Cancel; `BackRequested` is intercepted so `B` stays in-game)
/// - `X` (`west`) -> Square
/// - `Y` (`north`) -> Triangle
/// - `LB` (`l1`) / `RB` (`r1`) -> L / R
/// - `LT` (`l2`) -> Star (`star`)
/// - `RT` (`r2`) -> Double Star (`star-double`)
/// - `Menu` (`menu`) -> Start
/// - `View` (`options`) -> Select
pub const XBOX_ONE_DEFAULT_BINDINGS: &[(&str, &str)] = &[
    ("cross", "south"),
    ("circle", "east"),
    ("square", "west"),
    ("triangle", "north"),
    ("up", "dpad-up"),
    ("down", "dpad-down"),
    ("left", "dpad-left"),
    ("right", "dpad-right"),
    ("l", "l1"),
    ("r", "r1"),
    ("star", "l2"),
    ("star-double", "r2"),
    ("start", "menu"),
    ("select", "options"),
];

/// Build the Xbox One gamepad binding map (`action id -> positional input`), starting from
/// [`XBOX_ONE_DEFAULT_BINDINGS`] and applying any explicit per-action user overrides.
pub fn gamepad_map(overrides: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut map: BTreeMap<String, String> = XBOX_ONE_DEFAULT_BINDINGS
        .iter()
        .map(|&(action, input)| (action.to_string(), input.to_string()))
        .collect();
    for (action, input) in overrides {
        map.insert(action.clone(), input.clone());
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_use_xbox_triggers_instead_of_touchpad() {
        let map = gamepad_map(&BTreeMap::new());
        assert_eq!(map.len(), 14);
        assert_eq!(map["cross"], "south");
        assert_eq!(map["circle"], "east");
        assert_eq!(map["square"], "west");
        assert_eq!(map["triangle"], "north");
        assert_eq!(map["up"], "dpad-up");
        assert_eq!(map["down"], "dpad-down");
        assert_eq!(map["left"], "dpad-left");
        assert_eq!(map["right"], "dpad-right");
        assert_eq!(map["l"], "l1");
        assert_eq!(map["r"], "r1");
        assert_eq!(map["star"], "l2");
        assert_eq!(map["star-double"], "r2");
        assert_eq!(map["start"], "menu");
        assert_eq!(map["select"], "options");
        assert!(!map.values().any(|v| v == "touchpad"));
    }

    #[test]
    fn user_overrides_take_precedence() {
        let mut overrides = BTreeMap::new();
        overrides.insert("star".to_string(), "l3".to_string());
        let map = gamepad_map(&overrides);
        assert_eq!(map["star"], "l3");
        assert_eq!(map["star-double"], "r2");
    }
}
