//! macOS: Apple's GameController framework.

use crate::{Controller, RawGamepad, detect_kind};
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
