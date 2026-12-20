//! macOS: Apple's GameController framework.
//!
//! Vibration: each controller's haptics (`GCController.haptics`, macOS 11) makes a Core Haptics
//! engine; a pulse is one continuous haptic event of the pulse's length, its intensity the
//! stronger motor's and its sharpness high when the weak motor leads. Engines are kept per
//! controller on the haptics thread, the only one that plays them.

use divax_input_core::{Controller, RawGamepad, detect_kind};
use divax_input_core::{Pulse, Target};
use divax_core::GamepadLayout;
use objc2::rc::autoreleasepool;
use objc2::runtime::{AnyClass, AnyObject, Bool, Sel};
use objc2::{msg_send, sel};
use std::ffi::{CStr, c_char};

#[link(name = "GameController", kind = "framework")]
unsafe extern "C" {
    static GCHapticsLocalityDefault: *mut AnyObject;
}

#[link(name = "CoreHaptics", kind = "framework")]
unsafe extern "C" {
    static CHHapticEventTypeHapticContinuous: *mut AnyObject;
    static CHHapticEventParameterIDHapticIntensity: *mut AnyObject;
    static CHHapticEventParameterIDHapticSharpness: *mut AnyObject;
}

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
    let vendor = unsafe { ns_string(obj(controller, sel!(vendorName))) }
        .filter(|s| !s.trim().is_empty())
        .or_else(|| unsafe { ns_string(obj(controller, sel!(productCategory))) });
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
            paddle_left_1: false,
            paddle_left_2: false,
            paddle_right_1: false,
            paddle_right_2: false,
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
        id: controller as usize as u64,
        touch: false,
    })
}

thread_local! {
    /// Started engines by controller (its address, which is its id). Retained: released when
    /// the thread ends, which is never.
    static ENGINES: std::cell::RefCell<std::collections::HashMap<u64, usize>> = Default::default();
    /// Each controller's last player, retained until the next replaces it (it must outlive
    /// its pulse).
    static PLAYERS: std::cell::RefCell<std::collections::HashMap<u64, usize>> = Default::default();
}

/// The connected controller whose address is `id`, if it is still connected.
unsafe fn controller(id: u64) -> *mut AnyObject {
    let Some(class) = AnyClass::get(c"GCController") else {
        return std::ptr::null_mut();
    };
    unsafe {
        let list: *mut AnyObject = msg_send![class, controllers];
        if list.is_null() {
            return std::ptr::null_mut();
        }
        let count: usize = msg_send![list, count];
        (0..count)
            .map(|i| -> *mut AnyObject { msg_send![list, objectAtIndex: i] })
            .find(|&c| c as usize as u64 == id)
            .unwrap_or(std::ptr::null_mut())
    }
}

/// A started haptic engine for controller `id`, made the first time.
unsafe fn engine(id: u64) -> *mut AnyObject {
    if let Some(e) = ENGINES.with(|m| m.borrow().get(&id).copied()) {
        return e as *mut AnyObject;
    }
    unsafe {
        let haptics = obj(controller(id), sel!(haptics));
        if haptics.is_null() {
            return std::ptr::null_mut();
        }
        let engine: *mut AnyObject =
            msg_send![haptics, createEngineWithLocality: GCHapticsLocalityDefault];
        if engine.is_null() {
            return std::ptr::null_mut();
        }
        let started: Bool =
            msg_send![engine, startAndReturnError: std::ptr::null_mut::<*mut AnyObject>()];
        if !started.as_bool() {
            return std::ptr::null_mut();
        }
        // Kept for good: `createEngineWithLocality:` returns it autoreleased.
        let _: *mut AnyObject = msg_send![engine, retain];
        ENGINES.with(|m| m.borrow_mut().insert(id, engine as usize));
        engine
    }
}

/// An `NSArray` of `items` (autoreleased).
unsafe fn array(items: &[*mut AnyObject]) -> *mut AnyObject {
    let Some(class) = AnyClass::get(c"NSArray") else {
        return std::ptr::null_mut();
    };
    unsafe { msg_send![class, arrayWithObjects: items.as_ptr(), count: items.len()] }
}

/// `[[class alloc] init…]` released by the autorelease pool.
unsafe fn autorelease(object: *mut AnyObject) -> *mut AnyObject {
    if object.is_null() {
        return object;
    }
    unsafe { msg_send![object, autorelease] }
}

unsafe fn parameter(id: *mut AnyObject, value: f32) -> *mut AnyObject {
    let Some(class) = AnyClass::get(c"CHHapticEventParameter") else {
        return std::ptr::null_mut();
    };
    unsafe {
        let p: *mut AnyObject = msg_send![class, alloc];
        let p: *mut AnyObject = msg_send![p, initWithParameterID: id, value: value];
        autorelease(p)
    }
}

pub fn rumble(target: Target, pulse: Pulse) -> bool {
    autoreleasepool(|_| unsafe {
        let engine = engine(target.id);
        let (Some(event_class), Some(pattern_class)) =
            (AnyClass::get(c"CHHapticEvent"), AnyClass::get(c"CHHapticPattern"))
        else {
            return false;
        };
        if engine.is_null() {
            return false;
        }
        let intensity = pulse.strong.max(pulse.weak).clamp(0.0, 1.0);
        // Weak motor leading: crisp; strong motor leading: dull.
        let sharpness = if pulse.weak >= pulse.strong { 0.8 } else { 0.3 };
        let params = array(&[
            parameter(CHHapticEventParameterIDHapticIntensity, intensity),
            parameter(CHHapticEventParameterIDHapticSharpness, sharpness),
        ]);
        let event: *mut AnyObject = msg_send![event_class, alloc];
        let event: *mut AnyObject = msg_send![
            event,
            initWithEventType: CHHapticEventTypeHapticContinuous,
            parameters: params,
            relativeTime: 0.0f64,
            duration: f64::from(pulse.ms) / 1000.0
        ];
        let event = autorelease(event);
        if event.is_null() {
            return false;
        }
        let pattern: *mut AnyObject = msg_send![pattern_class, alloc];
        let pattern: *mut AnyObject = msg_send![
            pattern,
            initWithEvents: array(&[event]),
            parameters: array(&[]),
            error: std::ptr::null_mut::<*mut AnyObject>()
        ];
        let pattern = autorelease(pattern);
        if pattern.is_null() {
            return false;
        }
        let player: *mut AnyObject = msg_send![
            engine,
            createPlayerWithPattern: pattern,
            error: std::ptr::null_mut::<*mut AnyObject>()
        ];
        if player.is_null() {
            // The engine stopped (the controller slept, the app lost the device): start anew
            // next time.
            ENGINES.with(|m| m.borrow_mut().remove(&target.id));
            return false;
        }
        let ok: Bool = msg_send![
            player,
            startAtTime: 0.0f64,
            error: std::ptr::null_mut::<*mut AnyObject>()
        ];
        let _: *mut AnyObject = msg_send![player, retain];
        if let Some(old) = PLAYERS.with(|m| m.borrow_mut().insert(target.id, player as usize)) {
            let _: () = msg_send![old as *mut AnyObject, release];
        }
        ok.as_bool()
    })
}

/// Pulses end on their own: the event has the pulse's length.
pub fn stop(_: Target) {}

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
