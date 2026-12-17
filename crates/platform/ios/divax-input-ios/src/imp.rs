//! iOS: Apple's GameController framework + Core Haptics for both external MFi/DualSense/Xbox
//! gamepads and the phone's own Taptic Engine on touch presses.

use divax_core::GamepadLayout;
use divax_input_core::{Controller, Pulse, RawGamepad, Target, detect_kind};
use objc2::rc::autoreleasepool;
use objc2::runtime::{AnyClass, AnyObject, Bool, Sel};
use objc2::{msg_send, sel};
use std::ffi::{CStr, c_char, c_void};

unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

extern "C" fn play_ui_feedback(ctx: *mut c_void) {
    // SAFETY: `ctx` is the Box<(isize, f64)> handed to dispatch_async_f below.
    let (style, intensity) = *unsafe { Box::from_raw(ctx.cast::<(isize, f64)>()) };
    unsafe {
        let Some(cls) = AnyClass::get(c"UIImpactFeedbackGenerator") else {
            return;
        };
        let generator: *mut AnyObject = msg_send![cls, alloc];
        let generator: *mut AnyObject = msg_send![generator, initWithStyle: style];
        if generator.is_null() {
            return;
        }
        let _: () = msg_send![generator, prepare];
        let _: () = msg_send![generator, impactOccurredWithIntensity: intensity];
        let _: () = msg_send![generator, release];
    }
}

/// UIKit's Taptic Engine feedback, for devices where Core Haptics is unavailable
/// (iPhone 7 supports UIImpactFeedbackGenerator but not CHHapticEngine).
fn uikit_feedback(pulse: Pulse) -> bool {
    let intensity = pulse.strong.max(pulse.weak).clamp(0.0, 1.0);
    if intensity <= 0.0 {
        return false;
    }
    // UIImpactFeedbackStyle: light 0, medium 1, heavy 2.
    let style: isize = if intensity >= 0.75 {
        2
    } else if intensity >= 0.45 {
        1
    } else {
        0
    };
    let payload = Box::into_raw(Box::new((style, f64::from(intensity))));
    unsafe {
        dispatch_async_f(
            (&raw const _dispatch_main_q).cast(),
            payload.cast(),
            play_ui_feedback,
        );
    }
    true
}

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

pub fn monitor_background() {}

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

const DEVICE_ENGINE_KEY: u64 = u64::MAX;

thread_local! {
    static ENGINES: std::cell::RefCell<std::collections::HashMap<u64, usize>> = Default::default();
    static PLAYERS: std::cell::RefCell<std::collections::HashMap<u64, usize>> = Default::default();
}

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

unsafe fn engine(target: Target) -> *mut AnyObject {
    let key = if target.touch { DEVICE_ENGINE_KEY } else { target.id };
    if let Some(e) = ENGINES.with(|m| m.borrow().get(&key).copied()) {
        return e as *mut AnyObject;
    }
    unsafe {
        let engine: *mut AnyObject = if target.touch {
            let Some(cls) = AnyClass::get(c"CHHapticEngine") else {
                return std::ptr::null_mut();
            };
            let caps: *mut AnyObject = msg_send![cls, capabilitiesForHardware];
            let supports: Bool = if caps.is_null() {
                Bool::NO
            } else {
                msg_send![caps, supportsHaptics]
            };
            if !supports.as_bool() {
                return std::ptr::null_mut();
            }
            let e: *mut AnyObject = msg_send![cls, alloc];
            msg_send![e, initAndReturnError: std::ptr::null_mut::<*mut AnyObject>()]
        } else {
            let haptics = obj(controller(target.id), sel!(haptics));
            if haptics.is_null() {
                return std::ptr::null_mut();
            }
            let e: *mut AnyObject =
                msg_send![haptics, createEngineWithLocality: GCHapticsLocalityDefault];
            if !e.is_null() {
                let _: *mut AnyObject = msg_send![e, retain];
            }
            e
        };
        if engine.is_null() {
            return std::ptr::null_mut();
        }
        let started: Bool =
            msg_send![engine, startAndReturnError: std::ptr::null_mut::<*mut AnyObject>()];
        if !started.as_bool() {
            let _: () = msg_send![engine, release];
            return std::ptr::null_mut();
        }
        ENGINES.with(|m| m.borrow_mut().insert(key, engine as usize));
        engine
    }
}

unsafe fn array(items: &[*mut AnyObject]) -> *mut AnyObject {
    let Some(class) = AnyClass::get(c"NSArray") else {
        return std::ptr::null_mut();
    };
    unsafe { msg_send![class, arrayWithObjects: items.as_ptr(), count: items.len()] }
}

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
    let key = if target.touch { DEVICE_ENGINE_KEY } else { target.id };
    autoreleasepool(|_| unsafe {
        let engine = engine(target);
        let (Some(event_class), Some(pattern_class)) =
            (AnyClass::get(c"CHHapticEvent"), AnyClass::get(c"CHHapticPattern"))
        else {
            return false;
        };
        if engine.is_null() {
            return uikit_feedback(pulse);
        }
        let intensity = pulse.strong.max(pulse.weak).clamp(0.0, 1.0);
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
            return uikit_feedback(pulse);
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
            return uikit_feedback(pulse);
        }
        let player: *mut AnyObject = msg_send![
            engine,
            createPlayerWithPattern: pattern,
            error: std::ptr::null_mut::<*mut AnyObject>()
        ];
        if player.is_null() {
            ENGINES.with(|m| {
                if let Some(old) = m.borrow_mut().remove(&key) {
                    let _: () = msg_send![old as *mut AnyObject, release];
                }
            });
            return uikit_feedback(pulse);
        }
        let ok: Bool = msg_send![
            player,
            startAtTime: 0.0f64,
            error: std::ptr::null_mut::<*mut AnyObject>()
        ];
        if !ok.as_bool() {
            let _: () = msg_send![player, release];
            return uikit_feedback(pulse);
        }
        let _: *mut AnyObject = msg_send![player, retain];
        if let Some(old) = PLAYERS.with(|m| m.borrow_mut().insert(key, player as usize)) {
            let _: () = msg_send![old as *mut AnyObject, release];
        }
        true
    })
}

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
