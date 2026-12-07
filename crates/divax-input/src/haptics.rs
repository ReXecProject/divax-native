//! Vibration: what the game asks for ([`Effect`]), tuned for each kind of controller
//! ([`Model`]), and played by the operating system's backend.
//!
//! The Vita has no rumble, so the game never asks for any: DivaX makes its own as buttons are
//! pressed (`divax-cli/src/gamepad.rs`). An [`Effect`] says what happened; the [`Model`]'s
//! tuning turns it into the two motors' strengths and a length, because the same numbers feel
//! very different on a DualSense's voice coils, an Xbox pad's weighted motors and an 8BitDo's
//! small ones. Each system plays the result its own way:
//!
//! | System | Controllers | Touch controls |
//! | :--- | :--- | :--- |
//! | Linux | evdev force feedback (`FF_RUMBLE`): hid-playstation, xpad, hid-steam (Steam Deck), hid-microsoft, hid-nintendo … | – |
//! | Windows | XInput (`XInputSetState`), plus HID / `RawGameController` input on desktop | – |
//! | Xbox One (UWP) | Native Xbox One `Windows.Gaming.Input.Gamepad` + Impulse Triggers | – |
//! | macOS | GameController's haptics engine (Core Haptics) | – |
//! | Android | the controller's own vibrator (`InputDevice`) | the phone's vibrator |
//!
//! [`play`] never blocks: a thread starts the motors and stops them when the pulse ends (for
//! backends that do not time pulses themselves).

use crate::Controller;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// What happened, for the controller to say with a pulse. Later ones are stronger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Effect {
    /// A button outside songs: moving through a menu, confirming.
    Tick,
    /// A note button during a song.
    Note,
    /// A W (arrow) note: a face button and the d-pad direction of its colour pressed together
    /// (red ○ with →, green △ with ↑ …).
    Double,
    /// A Star note: a flick, or the Star binding.
    Star,
    /// A Double Star note.
    DoubleStar,
}

/// The kinds of controller that feel different enough to need their own tuning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Model {
    DualSense,
    DualShock4,
    XboxSeries,
    XboxOne,
    SteamDeck,
    EightBitDo,
    Switch,
    /// Anything else with motors.
    Generic,
    /// The phone itself, for the on-screen controls.
    Phone,
}

impl Model {
    /// The model a controller's name says it is.
    pub fn detect(name: &str) -> Self {
        let n = name.to_ascii_lowercase();
        if n.contains("steam deck")
            || n.contains("steamdeck")
            || n.contains("valve")
            || n.contains("neptune")
        {
            Self::SteamDeck
        } else if n.contains("dualsense") || n.contains("ps5") {
            Self::DualSense
        } else if n.contains("dualshock")
            || n.contains("ps4")
            || n.contains("ps3")
            || n.contains("sixaxis")
            || (n.contains("wireless controller") && n.contains("sony"))
        {
            Self::DualShock4
        } else if n.contains("8bitdo") {
            Self::EightBitDo
        } else if n.contains("series") || n.contains("xbox wireless controller") {
            // Series X|S pads call themselves "Xbox Wireless Controller" over Bluetooth with
            // newer firmware; the One's is "Xbox One …". Both have the same motors.
            Self::XboxSeries
        } else if n.contains("xbox") || n.contains("x-box") || n.contains("xinput") {
            Self::XboxOne
        } else if n.contains("nintendo")
            || n.contains("switch")
            || n.contains("pro controller")
            || n.contains("joy-con")
        {
            Self::Switch
        } else if n.contains("sony") || n.contains("playstation") {
            Self::DualShock4
        } else {
            Self::Generic
        }
    }

    /// `(strong motor, weak motor, milliseconds)` for `effect` at full strength.
    ///
    /// The strong (left, low-frequency) motor carries weight, the weak (right, high-frequency)
    /// one carries crispness: notes are mostly weak motor, short; Stars add the strong one.
    fn tuning(self, effect: Effect) -> (f32, f32, u32) {
        use Effect::*;
        use Model::*;
        // In songs the strongest motor runs at 90% for notes (✕ ○ □ △ and the d-pad alike), W
        // notes (both motors, longer) and Stars.
        // Lengths differ by model: the DualSense's voice coils stop at once, an Xbox pad's
        // weighted motors spin up slowly, an 8BitDo's small ones need longer to be felt.
        let (tick, note, star) = match self {
            DualSense => (22, 34, 60),
            DualShock4 => (20, 30, 55),
            XboxSeries | XboxOne => (20, 30, 55),
            SteamDeck => (20, 30, 52),
            EightBitDo | Generic => (30, 40, 65),
            Switch => (22, 32, 55),
            // Often a slow eccentric mass (a Galaxy A50's): under about 25 ms it does not spin up.
            Phone => (25, 35, 55),
        };
        let one_motor = self == Phone;
        let both = |strong: f32, weak: f32| if one_motor { (strong.max(weak), 0.0) } else { (strong, weak) };
        let ((s, w), ms) = match effect {
            Tick => (both(0.0, 0.45), tick),
            Note => (both(0.45, 0.9), note),
            Double => (both(0.9, 0.9), note + 12),
            Star => (both(0.9, 0.9), star),
            DoubleStar => (both(1.0, 1.0), star + 25),
        };
        (s, w, ms)
    }

    /// The pulse for `effect` at `strength` (0–1): motors scaled, length kept, so weak settings
    /// still feel like the same pulse.
    pub fn pulse(self, effect: Effect, strength: f32) -> Pulse {
        let (strong, weak, ms) = self.tuning(effect);
        let k = strength.clamp(0.0, 1.0);
        Pulse {
            strong: strong * k,
            weak: weak * k,
            ms,
        }
    }
}

/// Both motors' strengths (0–1) for `ms` milliseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pulse {
    pub strong: f32,
    pub weak: f32,
    pub ms: u32,
}

impl Pulse {
    fn silent(&self) -> bool {
        (self.strong <= 0.0 && self.weak <= 0.0) || self.ms == 0
    }
}

/// Where a pulse goes: a backend's handle for the controller, or the device itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Target {
    pub id: u64,
    pub touch: bool,
}

struct Worker {
    send: Sender<(Target, Pulse)>,
}

static WORKER: OnceLock<Mutex<Worker>> = OnceLock::new();

/// Play `effect` on `controller` at `strength` (0–1). Returns at once.
pub fn play(controller: &Controller, effect: Effect, strength: f32) {
    let model = if controller.touch {
        Model::Phone
    } else {
        Model::detect(&controller.name)
    };
    let pulse = model.pulse(effect, strength);
    if pulse.silent() {
        return;
    }
    {
        // The first of each kind is logged: what a press made, to check on a device.
        static SEEN: Mutex<Vec<(Effect, bool)>> = Mutex::new(Vec::new());
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.contains(&(effect, controller.touch)) {
            seen.push((effect, controller.touch));
            eprintln!("[haptics] first {effect:?} on {} ({model:?}): {pulse:?}", controller.name);
        }
    }
    let target = Target {
        id: controller.id,
        touch: controller.touch,
    };
    let worker = WORKER.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("divax-haptics".into())
            .spawn(move || run(receive));
        Mutex::new(Worker { send })
    });
    let _ = worker
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .send
        .send((target, pulse));
}

/// Play `effect` on the device itself (the phone, for its on-screen controls).
pub fn play_device(effect: Effect, strength: f32) {
    play(
        &Controller {
            name: String::new(),
            kind: crate::ControllerKind::PlayStation,
            raw: Default::default(),
            id: 0,
            touch: true,
        },
        effect,
        strength,
    );
}

/// Starts pulses as they come and stops each when it ends.
fn run(pulses: Receiver<(Target, Pulse)>) {
    let mut running: Vec<(Target, Instant)> = Vec::new();
    // Each controller's first result is logged, and every change of it after.
    let mut results: std::collections::HashMap<Target, bool> = Default::default();
    loop {
        let next = running.iter().map(|&(_, end)| end).min();
        let received = match next {
            Some(end) => pulses.recv_timeout(end.saturating_duration_since(Instant::now())),
            None => pulses.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match received {
            Ok((target, pulse)) => {
                // A new pulse replaces one still playing on the same controller.
                running.retain(|(t, _)| *t != target);
                let played = crate::os::rumble(target, pulse);
                if results.insert(target, played) != Some(played) {
                    eprintln!(
                        "[haptics] {} {}: {}",
                        if target.touch { "device" } else { "controller" },
                        target.id,
                        if played { "vibrating" } else { "no vibration (none, or refused)" }
                    );
                }
                if played {
                    running.push((target, Instant::now() + Duration::from_millis(pulse.ms.into())));
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let now = Instant::now();
        running.retain(|&(target, end)| {
            if end <= now {
                crate::os::stop(target);
                false
            } else {
                true
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_pick_their_tuning() {
        for (name, model) in [
            ("Steam Deck Controller", Model::SteamDeck),
            ("Valve Software Steam Deck", Model::SteamDeck),
            ("Valve Neptune Controller", Model::SteamDeck),
            ("DualSense Wireless Controller", Model::DualSense),
            ("Sony Interactive Entertainment Wireless Controller", Model::DualShock4),
            ("Wireless Controller (DUALSHOCK 4)", Model::DualShock4),
            ("PLAYSTATION(R)3 Controller", Model::DualShock4),
            ("Xbox Wireless Controller", Model::XboxSeries),
            ("Microsoft Xbox Series S|X Controller", Model::XboxSeries),
            ("Microsoft X-Box One S pad", Model::XboxOne),
            ("Xbox Controller 1", Model::XboxOne),
            ("8BitDo Pro 2", Model::EightBitDo),
            ("Nintendo Switch Pro Controller", Model::Switch),
            ("Switch Pro Controller", Model::Switch),
            ("GameSir G7 SE", Model::Generic),
            ("Backbone One", Model::Generic),
            ("Razer Kishi", Model::Generic),
            ("USB Gamepad", Model::Generic),
        ] {
            assert_eq!(Model::detect(name), model, "{name}");
        }
    }

    #[test]
    fn stars_are_stronger_and_longer_than_notes_and_ticks() {
        for model in [
            Model::DualSense,
            Model::DualShock4,
            Model::XboxSeries,
            Model::XboxOne,
            Model::SteamDeck,
            Model::EightBitDo,
            Model::Switch,
            Model::Generic,
            Model::Phone,
        ] {
            let p = |e| model.pulse(e, 1.0);
            let felt = |p: Pulse| p.strong.max(p.weak) * p.ms as f32;
            let order = [Effect::Tick, Effect::Note, Effect::Double, Effect::Star, Effect::DoubleStar].map(p);
            assert!(order.windows(2).all(|w| felt(w[0]) < felt(w[1])), "{model:?}");
            assert!(order.iter().all(|p| p.strong <= 1.0 && p.weak <= 1.0 && p.ms <= 100));
            // The levels asked for: notes, W notes and Stars at 90%.
            let top = |p: Pulse| p.strong.max(p.weak);
            for e in [Effect::Note, Effect::Double, Effect::Star] {
                assert_eq!(top(p(e)), 0.9, "{model:?} {e:?}");
            }
        }
        assert!(Model::Generic.pulse(Effect::Note, 0.0).silent());
        let half = Model::XboxOne.pulse(Effect::Star, 0.5);
        assert_eq!(half.ms, Model::XboxOne.pulse(Effect::Star, 1.0).ms);
    }
}
