//! The game's gamepad thread: reads every connected controller ([`divax_input`]) and plays the
//! player's bindings ([`divax_core::bindings`]) on the Vita's controls.
//!
//! It also makes the vibration the Vita never had ([`divax_input::haptics`]): each press is
//! felt on the controller it came from (the phone itself for the on-screen controls), as fits
//! the moment. In a song a note button is a crisp pulse, a W (arrow) note (face + d-pad pressed
//! together) and a Star (its binding, a front-panel swipe, or a stick flicked out) are heavier
//! ones at 90%, and a Double Star is strongest; in menus every press is a light tick.

use divax_boot::devices;
use divax_core::GamepadLayout;
use divax_core::bindings::{self, ACTIONS};
use divax_input::haptics::{self, Effect};
use divax_input::{ControllerKind, RawGamepad};
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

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

impl Mapping {
    fn target(&self, input: &str) -> Option<Target> {
        self.0.iter().find(|(i, _)| *i == input).map(|&(_, t)| t)
    }
}

/// How far (of 0x80) a stick must leave the centre to count as a flick.
const FLICK: u32 = 0x40;

/// What one controller held at the last look, to find new presses.
#[derive(Default)]
struct Held {
    inputs: Vec<&'static str>,
    flicked: [bool; 2],
    pair: Pair,
}

/// A face button and a d-pad direction pressed this close together are one W note.
const TOGETHER: Duration = Duration::from_millis(90);

/// When a face button and a d-pad direction were last pressed (touch or a controller).
#[derive(Default, Clone, Copy)]
struct Pair {
    face: Option<Instant>,
    dpad: Option<Instant>,
}

impl Pair {
    /// Note a new press of a Vita button (`SceCtrlData` bit); whether it completes a W note.
    fn press_bit(&mut self, bit: u32, now: Instant) -> bool {
        let face_mask = devices::button("cross")
            | devices::button("circle")
            | devices::button("square")
            | devices::button("triangle");
        let dpad_mask = devices::button("up")
            | devices::button("down")
            | devices::button("left")
            | devices::button("right");
        let face = bit & face_mask != 0;
        let dpad = bit & dpad_mask != 0;
        let near = |t: Option<Instant>| t.is_some_and(|t| now.duration_since(t) <= TOGETHER);
        let together = (face && near(self.dpad)) || (dpad && near(self.face));
        if face {
            self.face = Some(now);
        }
        if dpad {
            self.dpad = Some(now);
        }
        if together {
            // One W note: the next press starts afresh.
            *self = Self::default();
        }
        together
    }

    /// Note a new press of `button` (a `devices::button` name); whether it completes a W note.
    fn press(&mut self, button: &str, now: Instant) -> bool {
        self.press_bit(devices::button(button), now)
    }
}

/// The touch controls' last face and d-pad presses.
static TOUCH_PAIR: Mutex<Pair> = Mutex::new(Pair { face: None, dpad: None });

/// The pulse new presses on one controller call for, if any: the strongest of them.
fn feel(
    held: &mut Held,
    raw: &RawGamepad,
    kind: ControllerKind,
    deadzone: f32,
    mapping: &Mapping,
    song: bool,
) -> Option<Effect> {
    let now = divax_input::pressed_inputs(raw, kind);
    let at = Instant::now();
    let mut effect = None;
    for input in now.iter().filter(|i| !held.inputs.contains(i)) {
        let e = match mapping.target(input) {
            Some(_) if !song => Effect::Tick,
            Some(Target::Button(bit)) if held.pair.press_bit(bit, at) => Effect::Double,
            Some(Target::Button(_)) => Effect::Note,
            Some(Target::Star(false)) => Effect::Star,
            Some(Target::Star(true)) => Effect::DoubleStar,
            None => continue,
        };
        effect = effect.max(Some(e));
    }
    let sticks = divax_input::sticks(raw, deadzone);
    let out = |x: u8, y: u8| {
        (i32::from(x) - 0x80)
            .unsigned_abs()
            .max((i32::from(y) - 0x80).unsigned_abs())
            >= FLICK
    };
    let flicked = [out(sticks[0], sticks[1]), out(sticks[2], sticks[3])];
    let fresh = [flicked[0] && !held.flicked[0], flicked[1] && !held.flicked[1]];
    if song {
        if fresh[0] && fresh[1] {
            effect = effect.max(Some(Effect::DoubleStar));
        } else if fresh[0] || fresh[1] {
            effect = effect.max(Some(Effect::Star));
        }
    }
    held.inputs = now;
    held.flicked = flicked;
    effect
}

/// The vibration strength in use (its `f32` bits; 0 for none), for the touch controls.
static STRENGTH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// What the touch screen pressed, for the device's own vibration.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Touched<'a> {
    /// An on-screen button, by `devices::button` name.
    Button(&'a str),
    /// The on-screen Star button.
    Star,
    /// A finger landed on or swiped across the picture (the Vita's front panel): in a song, a Star.
    Panel,
}

/// The strongest pulse a batch of touch events calls for in one frame.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn touch_effect(pair: &mut Pair, whats: &[Touched], song: bool, at: Instant) -> Option<Effect> {
    let mut effect = None;
    for &what in whats {
        let e = match what {
            Touched::Panel if !song => continue,
            _ if !song => Effect::Tick,
            Touched::Star | Touched::Panel => Effect::Star,
            Touched::Button(name) => {
                if pair.press(name, at) {
                    Effect::Double
                } else {
                    Effect::Note
                }
            }
        };
        effect = effect.max(Some(e));
    }
    effect
}

/// The touch screen pressed one or more things in the same event: play the strongest pulse once,
/// so simultaneous W-note taps never race two vibration calls.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn touched_many(whats: &[Touched]) {
    if whats.is_empty() {
        return;
    }
    let strength = f32::from_bits(STRENGTH.load(std::sync::atomic::Ordering::Relaxed));
    if strength <= 0.0 {
        return;
    }
    let song = divax_rt::system::song_playing();
    let effect = {
        let mut pair = TOUCH_PAIR.lock().unwrap_or_else(|e| e.into_inner());
        touch_effect(&mut pair, whats, song, Instant::now())
    };
    if let Some(effect) = effect {
        haptics::play_device(effect, strength);
    }
}

/// Start the controller thread (windowed runs). `rumble`: vibration strength (0–1), `None`
/// for none.
pub fn spawn(layout: GamepadLayout, deadzone: f32, mapping: Mapping, rumble: Option<f32>) {
    STRENGTH.store(rumble.unwrap_or(0.0).to_bits(), std::sync::atomic::Ordering::Relaxed);
    let _ = std::thread::Builder::new()
        .name("divax-gamepad".into())
        .spawn(move || run(layout, deadzone, &mapping, rumble));
}

/// The vibration strength `input` asks for, if any.
pub fn rumble(input: &divax_core::InputSettings) -> Option<f32> {
    (input.rumble && input.rumble_strength > 0.0).then_some(input.rumble_strength.min(1.0))
}

fn stick_magnitude(sticks: [u8; 4]) -> u32 {
    sticks
        .iter()
        .map(|&s| (i32::from(s) - 0x80).unsigned_abs())
        .sum()
}

/// Whether the left and/or right stick (including L3/R3 clicks) is deflected past [`FLICK`].
fn stick_flicks(sticks: [u8; 4]) -> [bool; 2] {
    let out = |x: u8, y: u8| {
        (i32::from(x) - 0x80)
            .unsigned_abs()
            .max((i32::from(y) - 0x80).unsigned_abs())
            >= FLICK
    };
    [out(sticks[0], sticks[1]), out(sticks[2], sticks[3])]
}

fn run(layout: GamepadLayout, deadzone: f32, mapping: &Mapping, rumble: Option<f32>) {
    devices::boost_realtime_thread();
    divax_input::monitor_background();
    let mut had = false;
    let mut held: HashMap<(u64, bool), Held> = HashMap::new();
    let mut star_was = [false; 2];
    let mut announced = String::new();
    loop {
        let pads = divax_input::controllers(layout);
        let mut buttons = 0u32;
        let mut sticks = [0x80u8; 4];
        let mut star = [false; 2];
        let mut strongest = 0;
        let song = divax_rt::system::song_playing();
        for pad in &pads {
            let last = held.entry((pad.id, pad.touch)).or_default();
            if let Some(effect) = feel(last, &pad.raw, pad.kind, deadzone, mapping, song)
                && let Some(strength) = rumble
            {
                haptics::play(pad, effect, strength);
            }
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
        // Mirror stick flicks (and L3/R3 clicks, which deflect a centred stick) into Star touch
        // swipes so games whose Star notes default to the front touch screen (e.g. Project DIVA
        // F 2nd) register flicks out of the box.
        let [lf, rf] = stick_flicks(sticks);
        if lf && rf {
            star[1] = true;
        } else if lf || rf {
            star[0] = true;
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
                    let msg = format!("[gamepad] connected: {label}");
                    eprintln!("{msg}");
                    #[cfg(target_vendor = "uwp")]
                    divax_xbone::log::line(&msg);
                    announced = label;
                }
            }
            None if had => {
                announced.clear();
                eprintln!("[gamepad] disconnected");
                #[cfg(target_vendor = "uwp")]
                divax_xbone::log::line("[gamepad] disconnected");
            }
            None => {}
        }
        held.retain(|key, _| pads.iter().any(|p| (p.id, p.touch) == *key));
        had = !pads.is_empty();
        // 2000 Hz during songs (< 0.5 ms input latency), 1000 Hz in menus, 10 Hz when idle.
        if had {
            devices::sleep_precise(Duration::from_micros(if song { 500 } else { 1000 }));
        } else {
            std::thread::sleep(Duration::from_millis(100));
        }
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
    fn presses_are_felt_as_fits_the_moment() {
        let mapping = Mapping::new(&BTreeMap::new());
        let press = |raw: RawGamepad, song| {
            let mut held = Held::default();
            feel(&mut held, &raw, ControllerKind::Xbox, 0.15, &mapping, song)
        };
        let cross = RawGamepad { a: true, ..Default::default() };
        assert_eq!(press(cross.clone(), false), Some(Effect::Tick));
        assert_eq!(press(cross.clone(), true), Some(Effect::Note));
        let double = RawGamepad { touchpad_btn: true, ..Default::default() };
        assert_eq!(press(double, true), Some(Effect::DoubleStar));
        let flick = RawGamepad { lx: 1.0, ..Default::default() };
        assert_eq!(press(flick.clone(), true), Some(Effect::Star));
        assert_eq!(press(flick, false), None, "sticks move through menus without a pulse");
        // Held: felt once.
        let mut held = Held::default();
        assert!(feel(&mut held, &cross, ControllerKind::Xbox, 0.15, &mapping, true).is_some());
        assert!(feel(&mut held, &cross, ControllerKind::Xbox, 0.15, &mapping, true).is_none());
        // A W note: ○ and → together, at once or a few milliseconds apart.
        let w = RawGamepad { b: true, right: true, ..Default::default() };
        assert_eq!(press(w, true), Some(Effect::Double));
        let mut held = Held::default();
        let circle = RawGamepad { b: true, ..Default::default() };
        assert_eq!(feel(&mut held, &circle, ControllerKind::Xbox, 0.15, &mapping, true), Some(Effect::Note));
        let both = RawGamepad { b: true, right: true, ..Default::default() };
        assert_eq!(feel(&mut held, &both, ControllerKind::Xbox, 0.15, &mapping, true), Some(Effect::Double));
        let mut pair = Pair::default();
        let t = Instant::now();
        assert!(!pair.press("circle", t));
        assert!(!pair.press("right", t + TOGETHER * 2), "too far apart: two notes");
        // Both sticks flicked together: Double Star.
        let both_sticks = RawGamepad { lx: 1.0, rx: -1.0, ..Default::default() };
        assert_eq!(press(both_sticks, true), Some(Effect::DoubleStar));
        // Simultaneous touch W note produces one Double pulse, not two separate pulses.
        let mut tpair = Pair::default();
        assert_eq!(
            touch_effect(&mut tpair, &[Touched::Button("circle"), Touched::Button("right")], true, t),
            Some(Effect::Double)
        );
        assert_eq!(touch_effect(&mut tpair, &[Touched::Panel], true, t), Some(Effect::Star));
        assert_eq!(touch_effect(&mut tpair, &[Touched::Panel], false, t), None);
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
