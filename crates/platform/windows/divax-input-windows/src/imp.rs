//! Windows gamepad input:
//! - Desktop Windows: XInput (`xinput1_4.dll`) for Xbox and XInput-mode controllers (with
//!   vibration), plus WinRT `Windows.Gaming.Input.RawGameController` for DualSense, DualShock 4,
//!   Switch Pro / Joy-Con, Steam Deck HID, and generic USB/Bluetooth HID gamepads.
//! - Xbox One / UWP (`target_vendor = "uwp"`): native WinRT `Windows.Gaming.Input.Gamepad`
//!   (dedicated Xbox One controller mapping and Impulse Trigger haptics, without linking desktop
//!   `xinput1_4.dll`).

#[cfg(not(target_vendor = "uwp"))]
mod desktop {
    use divax_input_core::{
        Controller, ControllerKind, Pulse, RawGamepad, Target, detect_kind,
    };
    use divax_core::GamepadLayout;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::time::{Duration, Instant};
    use windows::Foundation::EventHandler;
    use windows::Gaming::Input::{
        GameControllerSwitchPosition, Gamepad, GamepadButtons, GamepadReading, GamepadVibration,
        IGameController, RawGameController,
    };
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
    use windows::core::Interface;
    use windows_sys::Win32::UI::Input::XboxController::{
        XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BACK, XINPUT_GAMEPAD_DPAD_DOWN,
        XINPUT_GAMEPAD_DPAD_LEFT, XINPUT_GAMEPAD_DPAD_RIGHT, XINPUT_GAMEPAD_DPAD_UP,
        XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_LEFT_THUMB, XINPUT_GAMEPAD_RIGHT_SHOULDER,
        XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_START, XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y,
        XINPUT_STATE, XINPUT_VIBRATION, XInputGetState, XInputSetState,
    };

    const SLOTS: usize = 4;
    const RAW_ID_BASE: u64 = 0x1000;
    const VENDOR_SONY: u16 = 0x054c;
    const VENDOR_NINTENDO: u16 = 0x057e;
    const VENDOR_VALVE: u16 = 0x28de;
    const RECHECK: Duration = Duration::from_secs(1);
    const OK: u32 = 0;

    static EMPTY_SINCE: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

    fn start() -> Instant {
        static START: OnceLock<Instant> = OnceLock::new();
        *START.get_or_init(Instant::now)
    }

    fn ensure_winrt() {
        // Safe to call on any thread: MTA succeeds, STA returns RPC_E_CHANGED_MODE which we ignore.
        // SAFETY: standard COM/WinRT apartment initialization.
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        static ADDED_HOOK: OnceLock<()> = OnceLock::new();
        ADDED_HOOK.get_or_init(|| {
            let _ = RawGameController::RawGameControllerAdded(&EventHandler::<RawGameController>::new(
                |_, _| Ok(()),
            ));
            // Also prime standard Gamepad discovery: on current Windows most
            // non-Xbox pads are exposed there instead of as raw HID controllers.
            let _ = Gamepad::GamepadAdded(&EventHandler::<Gamepad>::new(|_, _| Ok(())));
        });
    }

    pub fn monitor_background() {
        ensure_winrt();
    }

    /// Gamepad-API pads seen during enumeration, by controller id, for vibration.
    fn gamepads() -> &'static std::sync::Mutex<std::collections::HashMap<u64, Gamepad>> {
        static GAMEPADS: OnceLock<std::sync::Mutex<std::collections::HashMap<u64, Gamepad>>> =
            OnceLock::new();
        GAMEPADS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
    }

    fn motors(slot: u64, strong: f32, weak: f32) -> bool {
        // A standard Gamepad pad (registered by `read_raw_controllers`): vibrate it
        // through the Gamepad API, impulse triggers included like on Xbox One.
        {
            let pads = gamepads().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pad) = pads.get(&slot) {
                let trigger = if strong >= 0.6 {
                    f64::from((strong * 0.35).clamp(0.0, 0.5))
                } else {
                    0.0
                };
                return pad
                    .SetVibration(GamepadVibration {
                        LeftMotor: f64::from(strong.clamp(0.0, 1.0)),
                        RightMotor: f64::from(weak.clamp(0.0, 1.0)),
                        LeftTrigger: trigger,
                        RightTrigger: trigger,
                    })
                    .is_ok();
            }
        }
        let speed = |v: f32| (v.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16;
        let vibration = XINPUT_VIBRATION {
            wLeftMotorSpeed: speed(strong),
            wRightMotorSpeed: speed(weak),
        };
        slot < SLOTS as u64
            // SAFETY: reads the vibration it is given.
            && unsafe { XInputSetState(slot as u32, &vibration) } == OK
    }

    pub fn rumble(target: Target, pulse: Pulse) -> bool {
        motors(target.id, pulse.strong, pulse.weak)
    }

    pub fn stop(target: Target) {
        motors(target.id, 0.0, 0.0);
    }

    fn axis(v: i16) -> f32 {
        (f32::from(v) / 32767.0).clamp(-1.0, 1.0)
    }

    fn raw(state: &XINPUT_STATE) -> RawGamepad {
        let pad = &state.Gamepad;
        let on = |bit: u16| pad.wButtons & bit != 0;
        RawGamepad {
            a: on(XINPUT_GAMEPAD_A),
            b: on(XINPUT_GAMEPAD_B),
            x: on(XINPUT_GAMEPAD_X),
            y: on(XINPUT_GAMEPAD_Y),
            up: on(XINPUT_GAMEPAD_DPAD_UP),
            down: on(XINPUT_GAMEPAD_DPAD_DOWN),
            left: on(XINPUT_GAMEPAD_DPAD_LEFT),
            right: on(XINPUT_GAMEPAD_DPAD_RIGHT),
            left_shoulder: on(XINPUT_GAMEPAD_LEFT_SHOULDER),
            right_shoulder: on(XINPUT_GAMEPAD_RIGHT_SHOULDER),
            left_trigger: f32::from(pad.bLeftTrigger) / 255.0,
            right_trigger: f32::from(pad.bRightTrigger) / 255.0,
            menu: on(XINPUT_GAMEPAD_START),
            options: on(XINPUT_GAMEPAD_BACK),
            left_stick_btn: on(XINPUT_GAMEPAD_LEFT_THUMB),
            right_stick_btn: on(XINPUT_GAMEPAD_RIGHT_THUMB),
            touchpad_btn: false,
            paddle_left_1: false,
            paddle_left_2: false,
            paddle_right_1: false,
            paddle_right_2: false,
            lx: axis(pad.sThumbLX),
            ly: axis(pad.sThumbLY),
            rx: axis(pad.sThumbRX),
            ry: axis(pad.sThumbRY),
        }
    }

    fn raw_controller_id(roamable: &str, vid: u16, pid: u16, index: u32) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        if roamable.is_empty() {
            for b in [
                vid.to_le_bytes()[0],
                vid.to_le_bytes()[1],
                pid.to_le_bytes()[0],
                pid.to_le_bytes()[1],
                index as u8,
            ] {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        } else {
            for b in roamable.as_bytes() {
                h ^= u64::from(*b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
        h | RAW_ID_BASE
    }

    fn raw_display_name(vid: u16, pid: u16, reported: &str) -> String {
        let trimmed = reported.trim();
        if !trimmed.is_empty() {
            let lower = trimmed.to_ascii_lowercase();
            if vid == VENDOR_SONY
                && !lower.contains("sony")
                && !lower.contains("dual")
                && !lower.contains("playstation")
            {
                return format!("Sony {trimmed}");
            }
            return trimmed.to_string();
        }
        match (vid, pid) {
            (VENDOR_SONY, 0x0ce6 | 0x0df2) => "Sony DualSense Wireless Controller".into(),
            (VENDOR_SONY, _) => "Sony DualShock Controller".into(),
            (VENDOR_NINTENDO, 0x2009) => "Nintendo Switch Pro Controller".into(),
            (VENDOR_NINTENDO, _) => "Nintendo Switch Controller".into(),
            (VENDOR_VALVE, 0x1205) => "Valve Steam Deck Controller".into(),
            (VENDOR_VALVE, _) => "Valve Steam Controller".into(),
            _ => format!("HID Gamepad ({vid:04X}:{pid:04X})"),
        }
    }

    fn switch_dpad(switches: &[GameControllerSwitchPosition]) -> (bool, bool, bool, bool) {
        let Some(&pos) = switches.first() else {
            return (false, false, false, false);
        };
        let up = matches!(
            pos,
            GameControllerSwitchPosition::Up
                | GameControllerSwitchPosition::UpRight
                | GameControllerSwitchPosition::UpLeft
        );
        let right = matches!(
            pos,
            GameControllerSwitchPosition::Right
                | GameControllerSwitchPosition::UpRight
                | GameControllerSwitchPosition::DownRight
        );
        let down = matches!(
            pos,
            GameControllerSwitchPosition::Down
                | GameControllerSwitchPosition::DownRight
                | GameControllerSwitchPosition::DownLeft
        );
        let left = matches!(
            pos,
            GameControllerSwitchPosition::Left
                | GameControllerSwitchPosition::DownLeft
                | GameControllerSwitchPosition::UpLeft
        );
        (up, down, left, right)
    }

    fn raw_axis(axes: &[f64], index: usize, invert_y: bool) -> f32 {
        let Some(&v) = axes.get(index) else {
            return 0.0;
        };
        let centered = (v as f32 * 2.0 - 1.0).clamp(-1.0, 1.0);
        if invert_y { -centered } else { centered }
    }

    fn btn(buttons: &[bool], index: usize) -> bool {
        buttons.get(index).copied().unwrap_or(false)
    }

    fn map_raw_controller(
        vid: u16,
        _pid: u16,
        name: &str,
        layout: GamepadLayout,
        buttons: &[bool],
        switches: &[GameControllerSwitchPosition],
        axes: &[f64],
    ) -> (RawGamepad, ControllerKind) {
        let (up, down, left, right) = switch_dpad(switches);
        let mut r = RawGamepad {
            up,
            down,
            left,
            right,
            lx: raw_axis(axes, 0, false),
            ly: raw_axis(axes, 1, true),
            ..Default::default()
        };

        let kind = match vid {
            VENDOR_SONY => {
                // HID DualShock 4 / DualSense button ordering: Square, Cross, Circle, Triangle, ...
                r.x = btn(buttons, 0);
                r.a = btn(buttons, 1);
                r.b = btn(buttons, 2);
                r.y = btn(buttons, 3);
                r.left_shoulder = btn(buttons, 4);
                r.right_shoulder = btn(buttons, 5);
                let l2_dig = if btn(buttons, 6) { 1.0 } else { 0.0 };
                let r2_dig = if btn(buttons, 7) { 1.0 } else { 0.0 };
                if axes.len() >= 6 {
                    r.rx = raw_axis(axes, 2, false);
                    r.left_trigger = (axes[3] as f32).clamp(0.0, 1.0).max(l2_dig);
                    r.right_trigger = (axes[4] as f32).clamp(0.0, 1.0).max(r2_dig);
                    r.ry = raw_axis(axes, 5, true);
                } else {
                    r.rx = raw_axis(axes, 2, false);
                    r.ry = raw_axis(axes, 3, true);
                    r.left_trigger = l2_dig;
                    r.right_trigger = r2_dig;
                }
                r.options = btn(buttons, 8);
                r.menu = btn(buttons, 9);
                r.left_stick_btn = btn(buttons, 10);
                r.right_stick_btn = btn(buttons, 11);
                r.touchpad_btn = btn(buttons, 13);
                match layout {
                    GamepadLayout::Auto => ControllerKind::PlayStation,
                    other => detect_kind(other, Some(name), None),
                }
            }
            VENDOR_NINTENDO => {
                // Nintendo HID exposes B (south), A (east), Y (west), X (north) at indices 0..4.
                r.a = btn(buttons, 0);
                r.b = btn(buttons, 1);
                r.x = btn(buttons, 2);
                r.y = btn(buttons, 3);
                r.left_shoulder = btn(buttons, 4);
                r.right_shoulder = btn(buttons, 5);
                r.left_trigger = if btn(buttons, 6) { 1.0 } else { 0.0 };
                r.right_trigger = if btn(buttons, 7) { 1.0 } else { 0.0 };
                r.options = btn(buttons, 8);
                r.menu = btn(buttons, 9);
                r.left_stick_btn = btn(buttons, 10);
                r.right_stick_btn = btn(buttons, 11);
                r.rx = raw_axis(axes, 2, false);
                r.ry = raw_axis(axes, 3, true);
                match layout {
                    GamepadLayout::Auto => ControllerKind::SwitchPositional,
                    other => detect_kind(other, Some(name), None),
                }
            }
            _ => {
                // Valve Steam Deck HID and standard HID gamepads.
                r.a = btn(buttons, 0);
                r.b = btn(buttons, 1);
                r.x = btn(buttons, 2);
                r.y = btn(buttons, 3);
                r.left_shoulder = btn(buttons, 4);
                r.right_shoulder = btn(buttons, 5);
                if buttons.len() >= 10 {
                    r.left_trigger = if btn(buttons, 6) { 1.0 } else { 0.0 };
                    r.right_trigger = if btn(buttons, 7) { 1.0 } else { 0.0 };
                    r.options = btn(buttons, 8);
                    r.menu = btn(buttons, 9);
                    r.left_stick_btn = btn(buttons, 10);
                    r.right_stick_btn = btn(buttons, 11);
                } else {
                    r.options = btn(buttons, 6);
                    r.menu = btn(buttons, 7);
                    r.left_stick_btn = btn(buttons, 8);
                    r.right_stick_btn = btn(buttons, 9);
                }
                r.rx = raw_axis(axes, 2, false);
                r.ry = raw_axis(axes, 3, true);
                if axes.len() >= 6 {
                    r.left_trigger = r.left_trigger.max((axes[4] as f32).clamp(0.0, 1.0));
                    r.right_trigger = r.right_trigger.max((axes[5] as f32).clamp(0.0, 1.0));
                }
                detect_kind(layout, Some(name), None)
            }
        };

        (r, kind)
    }

    fn gamepad_raw(r: &GamepadReading) -> RawGamepad {
        let on = |btn: GamepadButtons| (r.Buttons.0 & btn.0) != 0;
        RawGamepad {
            a: on(GamepadButtons::A),
            b: on(GamepadButtons::B),
            x: on(GamepadButtons::X),
            y: on(GamepadButtons::Y),
            up: on(GamepadButtons::DPadUp),
            down: on(GamepadButtons::DPadDown),
            left: on(GamepadButtons::DPadLeft),
            right: on(GamepadButtons::DPadRight),
            left_shoulder: on(GamepadButtons::LeftShoulder),
            right_shoulder: on(GamepadButtons::RightShoulder),
            left_trigger: (r.LeftTrigger as f32).clamp(0.0, 1.0),
            right_trigger: (r.RightTrigger as f32).clamp(0.0, 1.0),
            menu: on(GamepadButtons::Menu),
            options: on(GamepadButtons::View),
            left_stick_btn: on(GamepadButtons::LeftThumbstick),
            right_stick_btn: on(GamepadButtons::RightThumbstick),
            touchpad_btn: false,
            paddle_left_1: false,
            paddle_left_2: false,
            paddle_right_1: false,
            paddle_right_2: false,
            lx: (r.LeftThumbstickX as f32).clamp(-1.0, 1.0),
            ly: (r.LeftThumbstickY as f32).clamp(-1.0, 1.0),
            rx: (r.RightThumbstickX as f32).clamp(-1.0, 1.0),
            ry: (r.RightThumbstickY as f32).clamp(-1.0, 1.0),
        }
    }

    /// The layout the enumeration worker uses, published by `controllers` callers.
    static LAYOUT_CODE: AtomicU32 = AtomicU32::new(0);
    /// When the current enumeration worker was spawned (ms since `start`).
    static WORKER_SPAWNED_MS: AtomicU64 = AtomicU64::new(0);

    fn layout_from_code(code: u32) -> GamepadLayout {
        match code {
            1 => GamepadLayout::PlayStation,
            2 => GamepadLayout::Xbox,
            3 => GamepadLayout::Switch,
            _ => GamepadLayout::Auto,
        }
    }

    /// Latest WinRT enumeration from the background worker, and when it landed.
    fn raw_snapshot() -> &'static std::sync::Mutex<(Vec<Controller>, Instant)> {
        static SNAPSHOT: OnceLock<std::sync::Mutex<(Vec<Controller>, Instant)>> = OnceLock::new();
        SNAPSHOT.get_or_init(|| {
            std::sync::Mutex::new((Vec::new(), Instant::now() - Duration::from_secs(3600)))
        })
    }

    /// Enumerate WinRT controllers on a worker thread. A controller removed or
    /// replugged mid-enumeration can leave a WinRT call blocked in the driver
    /// indefinitely; on the caller's thread that froze the whole game. Here the
    /// snapshot simply goes stale (treated as "no raw pads"), and a fresh worker
    /// is spawned to take over once the device settles.
    fn ensure_raw_worker() {
        let now_ms = start().elapsed().as_millis() as u64;
        let spawned = WORKER_SPAWNED_MS.load(Ordering::Relaxed);
        let stale = {
            let snap = raw_snapshot().lock().unwrap_or_else(|e| e.into_inner());
            snap.1.elapsed() > Duration::from_millis(400)
        };
        if spawned != 0 && (!stale || now_ms.saturating_sub(spawned) < 2000) {
            return;
        }
        if WORKER_SPAWNED_MS
            .compare_exchange(spawned, now_ms + 1, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("divax-winrt-pads".into())
            .spawn(|| {
                ensure_winrt();
                loop {
                    let layout = layout_from_code(LAYOUT_CODE.load(Ordering::Relaxed));
                    let mut found = Vec::new();
                    read_raw_controllers(layout, &mut found);
                    *raw_snapshot().lock().unwrap_or_else(|e| e.into_inner()) =
                        (found, Instant::now());
                    std::thread::sleep(Duration::from_millis(2));
                }
            });
    }

    fn read_raw_controllers(layout: GamepadLayout, found: &mut Vec<Controller>) {
        ensure_winrt();
        let Ok(list) = RawGameController::RawGameControllers() else {
            return;
        };
        let count = list.Size().unwrap_or(0);
        for i in 0..count {
            let Ok(raw_ctrl) = list.GetAt(i) else {
                continue;
            };
            let vid = raw_ctrl.HardwareVendorId().unwrap_or(0);
            let pid = raw_ctrl.HardwareProductId().unwrap_or(0);
            let reported = raw_ctrl
                .DisplayName()
                .map(|s| s.to_string_lossy())
                .unwrap_or_default();
            let name = raw_display_name(vid, pid, &reported);
            let roamable = raw_ctrl
                .NonRoamableId()
                .map(|s| s.to_string_lossy())
                .unwrap_or_default();
            let id = raw_controller_id(&roamable, vid, pid, i);
            // Controllers Windows also exposes as a standard Gamepad (most modern
            // DualShock/DualSense/Switch/generic pads on current Windows): read
            // those through the Gamepad API's standardized layout instead of
            // skipping them. An Xbox pad then also appears here beside its XInput
            // entry; that only duplicates its state, which callers OR together.
            if let Ok(gc) = raw_ctrl.cast::<IGameController>()
                && let Ok(gp) = Gamepad::FromGameController(&gc)
            {
                let Ok(reading) = gp.GetCurrentReading() else {
                    continue;
                };
                let kind = detect_kind(layout, Some(&name), None);
                gamepads()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id, gp);
                found.push(Controller {
                    name,
                    kind,
                    raw: gamepad_raw(&reading),
                    id,
                    touch: false,
                });
                continue;
            }
            let button_count = raw_ctrl.ButtonCount().unwrap_or(0).max(0) as usize;
            let switch_count = raw_ctrl.SwitchCount().unwrap_or(0).max(0) as usize;
            let axis_count = raw_ctrl.AxisCount().unwrap_or(0).max(0) as usize;
            if button_count < 4 || axis_count < 2 {
                continue;
            }
            let mut buttons = vec![false; button_count.min(64)];
            let mut switches = vec![GameControllerSwitchPosition::Center; switch_count.min(4)];
            let mut axes = vec![0.5f64; axis_count.min(16)];
            if raw_ctrl
                .GetCurrentReading(&mut buttons, &mut switches, &mut axes)
                .is_err()
            {
                continue;
            }
            let (raw, kind) =
                map_raw_controller(vid, pid, &name, layout, &buttons, &switches, &axes);
            found.push(Controller {
                name,
                kind,
                raw,
                id,
                touch: false,
            });
        }
        // Forget Gamepad-API pads that are gone, so vibration cannot reach them.
        gamepads()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id, _| found.iter().any(|c| c.id == *id));
    }

    pub fn controllers(layout: GamepadLayout) -> Vec<Controller> {
        let now = start().elapsed().as_millis() as u64 + 1;
        let mut found = Vec::new();
        for (slot, empty) in EMPTY_SINCE.iter().enumerate() {
            let since = empty.load(Ordering::Relaxed);
            if since != 0 && now.saturating_sub(since) < RECHECK.as_millis() as u64 {
                continue;
            }
            // SAFETY: writes the state it is given.
            let mut state: XINPUT_STATE = unsafe { std::mem::zeroed() };
            if unsafe { XInputGetState(slot as u32, &mut state) } != OK {
                empty.store(now, Ordering::Relaxed);
                continue;
            }
            empty.store(0, Ordering::Relaxed);
            let kind = match layout {
                GamepadLayout::Auto => ControllerKind::Xbox,
                other => detect_kind(other, None, None),
            };
            found.push(Controller {
                name: format!("Xbox Controller {}", slot + 1),
                kind,
                raw: raw(&state),
                id: slot as u64,
                touch: false,
            });
        }
        // WinRT pads come from the background enumeration worker's snapshot (see
        // `ensure_raw_worker`): a snapshot that stopped refreshing means the
        // worker is stuck in a COM call, and those pads read as disconnected
        // instead of freezing this thread.
        LAYOUT_CODE.store(
            match layout {
                GamepadLayout::Auto => 0,
                GamepadLayout::PlayStation => 1,
                GamepadLayout::Xbox => 2,
                GamepadLayout::Switch => 3,
            },
            Ordering::Relaxed,
        );
        ensure_raw_worker();
        {
            let snap = raw_snapshot().lock().unwrap_or_else(|e| e.into_inner());
            if snap.1.elapsed() <= Duration::from_millis(400) {
                found.extend(snap.0.iter().cloned());
            }
        }
        found
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use divax_input_core::pressed_inputs;

        #[test]
        fn axes_and_buttons_read_as_on_other_systems() {
            let mut state: XINPUT_STATE = unsafe { std::mem::zeroed() };
            state.Gamepad.wButtons =
                XINPUT_GAMEPAD_A | XINPUT_GAMEPAD_START | XINPUT_GAMEPAD_DPAD_LEFT;
            state.Gamepad.sThumbLY = i16::MAX;
            state.Gamepad.sThumbRX = i16::MIN;
            state.Gamepad.bRightTrigger = 255;
            let r = raw(&state);
            assert!(r.a && r.menu && r.left && !r.b && !r.options);
            assert_eq!((r.ly, r.rx, r.right_trigger), (1.0, -1.0, 1.0));
            assert_eq!(
                pressed_inputs(&r, ControllerKind::Xbox),
                ["south", "dpad-left", "r2", "menu"]
            );
        }

        #[test]
        fn raw_game_controller_maps_dualsense_switch_and_steam_deck() {
            // DualSense: Cross is button[1], Triangle is button[3], triggers on axes[3..5].
            let mut ds_buttons = vec![false; 14];
            ds_buttons[1] = true; // Cross (south)
            ds_buttons[13] = true; // Touchpad click
            let ds_axes = [0.5, 0.0, 0.5, 0.8, 0.0, 0.5]; // LY full up, L2 = 0.8
            let (ds_raw, ds_kind) = map_raw_controller(
                VENDOR_SONY,
                0x0ce6,
                "Sony DualSense Wireless Controller",
                GamepadLayout::Auto,
                &ds_buttons,
                &[GameControllerSwitchPosition::UpRight],
                &ds_axes,
            );
            assert_eq!(ds_kind, ControllerKind::PlayStation);
            assert!(ds_raw.a && ds_raw.touchpad_btn && ds_raw.up && ds_raw.right);
            assert_eq!(ds_raw.ly, 1.0);
            assert!((ds_raw.left_trigger - 0.8).abs() < 1e-5);
            assert_eq!(
                pressed_inputs(&ds_raw, ds_kind),
                ["south", "dpad-up", "dpad-right", "l2", "touchpad"]
            );

            // Switch Pro: positional B (button[0]) -> south, SwitchPositional keeps it south.
            let mut sw_buttons = vec![false; 12];
            sw_buttons[0] = true;
            let (sw_raw, sw_kind) = map_raw_controller(
                VENDOR_NINTENDO,
                0x2009,
                "Nintendo Switch Pro Controller",
                GamepadLayout::Auto,
                &sw_buttons,
                &[],
                &[0.5, 0.5, 0.5, 0.5],
            );
            assert_eq!(sw_kind, ControllerKind::SwitchPositional);
            assert_eq!(pressed_inputs(&sw_raw, sw_kind), ["south"]);

            // Valve Steam Deck HID fallback.
            let mut sd_buttons = vec![false; 12];
            sd_buttons[2] = true; // X (west)
            sd_buttons[9] = true; // Start (menu)
            let (sd_raw, sd_kind) = map_raw_controller(
                VENDOR_VALVE,
                0x1205,
                "Valve Steam Deck Controller",
                GamepadLayout::Auto,
                &sd_buttons,
                &[GameControllerSwitchPosition::Left],
                &[0.5, 0.5, 0.5, 0.5],
            );
            assert_eq!(sd_kind, ControllerKind::Xbox);
            assert_eq!(
                pressed_inputs(&sd_raw, sd_kind),
                ["west", "dpad-left", "menu"]
            );
            assert!(raw_controller_id("id-1", VENDOR_SONY, 0x0ce6, 0) >= RAW_ID_BASE);
        }
    }
}

#[cfg(target_vendor = "uwp")]
mod uwp {
    use divax_input_core::{Controller, ControllerKind, Pulse, RawGamepad, Target};
    use divax_core::GamepadLayout;
    use std::sync::OnceLock;
    use windows::Foundation::EventHandler;
    use windows::Gaming::Input::{Gamepad, GamepadButtons, GamepadReading, GamepadVibration};
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};

    pub fn monitor_background() {
        static INIT: OnceLock<()> = OnceLock::new();
        // SAFETY: ensures the polling thread initializes WinRT MTA.
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        INIT.get_or_init(|| {
            // Subscribing to `GamepadAdded` primes WinRT controller discovery immediately on Xbox One.
            let _ = Gamepad::GamepadAdded(&EventHandler::<Gamepad>::new(|_, _| Ok(())));
        });
    }

    fn motors(slot: u64, strong: f32, weak: f32) -> bool {
        let Ok(list) = Gamepad::Gamepads() else {
            return false;
        };
        let Ok(pad) = list.GetAt(slot as u32) else {
            return false;
        };
        let trigger = if strong >= 0.6 {
            f64::from((strong * 0.35).clamp(0.0, 0.5))
        } else {
            0.0
        };
        let vibration = GamepadVibration {
            LeftMotor: f64::from(strong.clamp(0.0, 1.0)),
            RightMotor: f64::from(weak.clamp(0.0, 1.0)),
            LeftTrigger: trigger,
            RightTrigger: trigger,
        };
        pad.SetVibration(vibration).is_ok()
    }

    pub fn rumble(target: Target, pulse: Pulse) -> bool {
        motors(target.id, pulse.strong, pulse.weak)
    }

    pub fn stop(target: Target) {
        motors(target.id, 0.0, 0.0);
    }

    fn raw(r: &GamepadReading) -> RawGamepad {
        let on = |btn: GamepadButtons| (r.Buttons.0 & btn.0) != 0;
        RawGamepad {
            a: on(GamepadButtons::A),
            b: on(GamepadButtons::B),
            x: on(GamepadButtons::X),
            y: on(GamepadButtons::Y),
            up: on(GamepadButtons::DPadUp),
            down: on(GamepadButtons::DPadDown),
            left: on(GamepadButtons::DPadLeft),
            right: on(GamepadButtons::DPadRight),
            left_shoulder: on(GamepadButtons::LeftShoulder),
            right_shoulder: on(GamepadButtons::RightShoulder),
            left_trigger: (r.LeftTrigger as f32).clamp(0.0, 1.0),
            right_trigger: (r.RightTrigger as f32).clamp(0.0, 1.0),
            menu: on(GamepadButtons::Menu),
            options: on(GamepadButtons::View),
            left_stick_btn: on(GamepadButtons::LeftThumbstick),
            right_stick_btn: on(GamepadButtons::RightThumbstick),
            touchpad_btn: false,
            paddle_left_1: false,
            paddle_left_2: false,
            paddle_right_1: false,
            paddle_right_2: false,
            lx: (r.LeftThumbstickX as f32).clamp(-1.0, 1.0),
            ly: (r.LeftThumbstickY as f32).clamp(-1.0, 1.0),
            rx: (r.RightThumbstickX as f32).clamp(-1.0, 1.0),
            ry: (r.RightThumbstickY as f32).clamp(-1.0, 1.0),
        }
    }

    pub fn controllers(_layout: GamepadLayout) -> Vec<Controller> {
        let Ok(list) = Gamepad::Gamepads() else {
            return Vec::new();
        };
        let count = list.Size().unwrap_or(0);
        let mut found = Vec::with_capacity(count as usize);
        let kind = ControllerKind::Xbox;
        for i in 0..count {
            let Ok(pad) = list.GetAt(i) else {
                continue;
            };
            let Ok(reading) = pad.GetCurrentReading() else {
                continue;
            };
            found.push(Controller {
                name: format!("Xbox One Controller {}", i + 1),
                kind,
                raw: raw(&reading),
                id: u64::from(i),
                touch: false,
            });
        }
        found
    }
}

#[cfg(not(target_vendor = "uwp"))]
pub use desktop::{controllers, monitor_background, rumble, stop};

#[cfg(target_vendor = "uwp")]
pub use uwp::{controllers, monitor_background, rumble, stop};
