//! Android: apps cannot open `/dev/input`, so controllers come from the activity's input queue.
//! The game window hands each gamepad key and motion event to [`key`] and [`motion`], keyed by
//! the event's device id; [`controllers`] reads the state they leave. The on-screen controls
//! are one more controller ([`set_touch`]).
//!
//! Vibration ([`rumble`]) is Java's, through JNI: a controller's own motors
//! (`InputDevice.getVibratorManager()`, both motors apart, from Android 12; `getVibrator()`
//! before), and the phone's vibrator for the on-screen controls. The manifest asks for
//! `android.permission.VIBRATE`.
//!
//! Key codes and axes are Android's (`android/keycodes.h`, `android/input.h`). Android's stick
//! y axes grow downwards; [`RawGamepad`] wants them growing upwards, as Apple's.

use super::haptics::{Pulse, Target};
use super::{Controller, ControllerKind, RawGamepad, detect_kind};
use divax_core::GamepadLayout;
use std::sync::Mutex;

// Key codes.
const DPAD_UP: i32 = 19;
const DPAD_DOWN: i32 = 20;
const DPAD_LEFT: i32 = 21;
const DPAD_RIGHT: i32 = 22;
const BUTTON_A: i32 = 96;
const BUTTON_B: i32 = 97;
const BUTTON_X: i32 = 99;
const BUTTON_Y: i32 = 100;
const BUTTON_L1: i32 = 102;
const BUTTON_R1: i32 = 103;
const BUTTON_L2: i32 = 104;
const BUTTON_R2: i32 = 105;
const BUTTON_THUMBL: i32 = 106;
const BUTTON_THUMBR: i32 = 107;
const BUTTON_START: i32 = 108;
const BUTTON_SELECT: i32 = 109;
const BUTTON_MODE: i32 = 110;

// Axes.
pub const AXIS_X: usize = 0;
pub const AXIS_Y: usize = 1;
pub const AXIS_Z: usize = 11;
pub const AXIS_RX: usize = 12;
pub const AXIS_RY: usize = 13;
pub const AXIS_RZ: usize = 14;
pub const AXIS_HAT_X: usize = 15;
pub const AXIS_HAT_Y: usize = 16;
pub const AXIS_LTRIGGER: usize = 17;
pub const AXIS_RTRIGGER: usize = 18;
pub const AXIS_GAS: usize = 22;
pub const AXIS_BRAKE: usize = 23;
/// The axes [`motion`] reads, in this order.
pub const AXES: [usize; 12] = [
    AXIS_X,
    AXIS_Y,
    AXIS_Z,
    AXIS_RX,
    AXIS_RY,
    AXIS_RZ,
    AXIS_HAT_X,
    AXIS_HAT_Y,
    AXIS_LTRIGGER,
    AXIS_RTRIGGER,
    AXIS_GAS,
    AXIS_BRAKE,
];

struct Pad {
    device: i32,
    name: String,
    raw: RawGamepad,
    /// The d-pad as a hat (most Bluetooth controllers) or as keys (some USB ones): both count.
    hat: [bool; 4],
    keys: [bool; 4],
    /// Whether this controller actively uses Android's primary right-stick axes (`Z`/`RZ`).
    has_z_rz: bool,
    /// Whether `RX`/`RY` has been observed near center (guards against controllers that expose
    /// analog triggers idling at `-1.0` on `RX`/`RY`).
    rx_ry_centered: bool,
}

struct State {
    pads: Vec<Pad>,
    touch: Option<RawGamepad>,
}

static STATE: Mutex<State> = Mutex::new(State {
    pads: Vec::new(),
    touch: None,
});

fn with_pad<R>(device: i32, name: &str, f: impl FnOnce(&mut Pad) -> R) -> R {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let at = match state.pads.iter().position(|p| p.device == device) {
        Some(at) => at,
        None => {
            state.pads.push(Pad {
                device,
                name: name.to_string(),
                raw: RawGamepad::default(),
                hat: [false; 4],
                keys: [false; 4],
                has_z_rz: false,
                rx_ry_centered: false,
            });
            state.pads.len() - 1
        }
    };
    let pad = &mut state.pads[at];
    let out = f(pad);
    let [up, down, left, right] = [0, 1, 2, 3].map(|i| pad.hat[i] || pad.keys[i]);
    (pad.raw.up, pad.raw.down, pad.raw.left, pad.raw.right) = (up, down, left, right);
    out
}

/// A key event from a gamepad (`AINPUT_SOURCE_GAMEPAD` or `_JOYSTICK`) on `device`. Returns
/// whether it was a controller button, so the window can leave other keys to the system.
pub fn key(device: i32, name: &str, code: i32, down: bool) -> bool {
    with_pad(device, name, |pad| {
        let r = &mut pad.raw;
        match code {
            BUTTON_A => r.a = down,
            BUTTON_B => r.b = down,
            BUTTON_X => r.x = down,
            BUTTON_Y => r.y = down,
            BUTTON_L1 => r.left_shoulder = down,
            BUTTON_R1 => r.right_shoulder = down,
            // Digital triggers; analog ones also move AXIS_LTRIGGER / _RTRIGGER.
            BUTTON_L2 => r.left_trigger = if down { 1.0 } else { 0.0 },
            BUTTON_R2 => r.right_trigger = if down { 1.0 } else { 0.0 },
            BUTTON_THUMBL => r.left_stick_btn = down,
            BUTTON_THUMBR => r.right_stick_btn = down,
            BUTTON_START => r.menu = down,
            BUTTON_SELECT => r.options = down,
            BUTTON_MODE => r.touchpad_btn = down,
            DPAD_UP => pad.keys[0] = down,
            DPAD_DOWN => pad.keys[1] = down,
            DPAD_LEFT => pad.keys[2] = down,
            DPAD_RIGHT => pad.keys[3] = down,
            _ => return false,
        }
        true
    })
}

/// A motion event from a joystick on `device`: the values of [`AXES`], in that order.
pub fn motion(device: i32, name: &str, axes: [f32; AXES.len()]) {
    with_pad(device, name, |pad| {
        let [x, y, z, rx, ry, rz, hat_x, hat_y, lt, rt, gas, brake] = axes;
        if z.abs() > 0.05 || rz.abs() > 0.05 {
            pad.has_z_rz = true;
        }
        if rx.abs() < 0.25 && ry.abs() < 0.25 {
            pad.rx_ry_centered = true;
        }
        let (right_x, right_y) = if !pad.has_z_rz && pad.rx_ry_centered && (rx.abs() > 0.05 || ry.abs() > 0.05) {
            (rx, ry)
        } else {
            (z, rz)
        };
        let r = &mut pad.raw;
        (r.lx, r.ly, r.rx, r.ry) = (x, -y, right_x, -right_y);
        r.left_trigger = lt.max(brake);
        r.right_trigger = rt.max(gas);
        pad.hat = [hat_y < -0.5, hat_y > 0.5, hat_x < -0.5, hat_x > 0.5];
    });
}

/// `device` was disconnected.
pub fn forget(device: i32) {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.pads.retain(|p| p.device != device);
}

/// The on-screen controls' state, or `None` while they are hidden.
pub fn set_touch(raw: Option<RawGamepad>) {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).touch = raw;
}

pub fn monitor_background() {}

pub fn controllers(layout: GamepadLayout) -> Vec<Controller> {
    let state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<Controller> = state
        .pads
        .iter()
        .map(|p| {
            // Android key-layout files already normalize controller buttons by physical position
            // (including Nintendo Switch controllers), so Nintendo pads keep positional mapping.
            let kind = match detect_kind(layout, Some(&p.name), None) {
                ControllerKind::SwitchLabelled if layout == GamepadLayout::Auto => {
                    ControllerKind::SwitchPositional
                }
                other => other,
            };
            Controller {
                name: p.name.clone(),
                kind,
                raw: p.raw.clone(),
                id: p.device as u32 as u64,
                touch: false,
            }
        })
        .collect();
    if let Some(raw) = &state.touch {
        out.push(Controller {
            name: "Touch screen".into(),
            kind: ControllerKind::PlayStation,
            raw: raw.clone(),
            id: 0,
            touch: true,
        });
    }
    out
}

mod jni {
    //! The few JNI calls vibration needs. Every call happens on the haptics thread, attached to
    //! the VM for good (as a daemon), inside a local frame so references do not pile up.

    use jni_sys::{JNI_OK, JNI_VERSION_1_6, JNIEnv, JavaVM, jclass, jmethodID, jobject, jvalue};
    use std::ffi::{CString, c_void};

    pub struct Env(pub *mut JNIEnv);

    impl Env {
        /// This thread's environment, attaching it the first time.
        pub fn get() -> Option<Self> {
            let vm = ndk_context::android_context().vm() as *mut JavaVM;
            if vm.is_null() {
                return None;
            }
            let mut env: *mut c_void = std::ptr::null_mut();
            // SAFETY: `vm` is the process's VM, as android-activity recorded it.
            unsafe {
                if ((**vm).v1_4.GetEnv)(vm, &mut env, JNI_VERSION_1_6) != JNI_OK
                    && ((**vm).v1_4.AttachCurrentThreadAsDaemon)(vm, &mut env, std::ptr::null_mut())
                        != JNI_OK
                {
                    return None;
                }
            }
            (!env.is_null()).then_some(Self(env.cast()))
        }

        /// Run `f` in a local frame; a Java exception it leaves is cleared (and makes it fail).
        pub fn frame<R>(&self, f: impl FnOnce(&Self) -> Option<R>) -> Option<R> {
            let e = self.0;
            // SAFETY: a valid environment of this thread.
            unsafe {
                if ((**e).v1_6.PushLocalFrame)(e, 32) != JNI_OK {
                    return None;
                }
                let out = f(self);
                let failed = self.check();
                ((**e).v1_6.PopLocalFrame)(e, std::ptr::null_mut());
                if failed { None } else { out }
            }
        }

        /// Clear a pending exception; true if there was one.
        pub fn check(&self) -> bool {
            let e = self.0;
            // SAFETY: as above.
            unsafe {
                let pending = ((**e).v1_6.ExceptionCheck)(e);
                if pending {
                    // Into the log (System.err), then gone.
                    ((**e).v1_6.ExceptionDescribe)(e);
                    ((**e).v1_6.ExceptionClear)(e);
                }
                pending
            }
        }

        fn nonnull<T>(&self, p: *mut T) -> Option<*mut T> {
            if self.check() || p.is_null() { None } else { Some(p) }
        }

        pub fn class(&self, name: &str) -> Option<jclass> {
            let name = CString::new(name).ok()?;
            // SAFETY: as above; `name` is a valid C string.
            self.nonnull(unsafe { ((**self.0).v1_6.FindClass)(self.0, name.as_ptr()) })
        }

        pub fn method(&self, class: jclass, name: &str, sig: &str) -> Option<jmethodID> {
            let (name, sig) = (CString::new(name).ok()?, CString::new(sig).ok()?);
            // SAFETY: as above.
            self.nonnull(unsafe {
                ((**self.0).v1_6.GetMethodID)(self.0, class, name.as_ptr(), sig.as_ptr())
            })
        }

        pub fn static_method(&self, class: jclass, name: &str, sig: &str) -> Option<jmethodID> {
            let (name, sig) = (CString::new(name).ok()?, CString::new(sig).ok()?);
            // SAFETY: as above.
            self.nonnull(unsafe {
                ((**self.0).v1_6.GetStaticMethodID)(self.0, class, name.as_ptr(), sig.as_ptr())
            })
        }

        /// `object.method(args)` returning an object (null: `None`).
        pub fn object(&self, object: jobject, method: jmethodID, args: &[jvalue]) -> Option<jobject> {
            // SAFETY: `method` belongs to `object`'s class and `args` match its signature.
            self.nonnull(unsafe { ((**self.0).v1_6.CallObjectMethodA)(self.0, object, method, args.as_ptr()) })
        }

        pub fn static_object(&self, class: jclass, method: jmethodID, args: &[jvalue]) -> Option<jobject> {
            // SAFETY: as for `object`.
            self.nonnull(unsafe {
                ((**self.0).v1_6.CallStaticObjectMethodA)(self.0, class, method, args.as_ptr())
            })
        }

        pub fn boolean(&self, object: jobject, method: jmethodID) -> bool {
            // SAFETY: as for `object`; no arguments.
            let v = unsafe { ((**self.0).v1_6.CallBooleanMethodA)(self.0, object, method, std::ptr::null()) };
            !self.check() && v
        }

        pub fn void(&self, object: jobject, method: jmethodID, args: &[jvalue]) -> bool {
            // SAFETY: as for `object`.
            unsafe { ((**self.0).v1_6.CallVoidMethodA)(self.0, object, method, args.as_ptr()) };
            !self.check()
        }

        pub fn string(&self, s: &str) -> Option<jobject> {
            let s = CString::new(s).ok()?;
            // SAFETY: as above.
            self.nonnull(unsafe { ((**self.0).v1_6.NewStringUTF)(self.0, s.as_ptr()) })
        }

        /// `new class(args)` through the constructor of signature `sig`.
        pub fn new_object(&self, class: jclass, sig: &str, args: &[jvalue]) -> Option<jobject> {
            let init = self.method(class, "<init>", sig)?;
            // SAFETY: `init` is `class`'s constructor and `args` match it.
            self.nonnull(unsafe { ((**self.0).v1_6.NewObjectA)(self.0, class, init, args.as_ptr()) })
        }

        /// A Java string's text.
        pub fn text(&self, s: jobject) -> Option<String> {
            // SAFETY: `s` is a `java.lang.String`; the chars are released before returning.
            unsafe {
                let chars = ((**self.0).v1_6.GetStringUTFChars)(self.0, s, std::ptr::null_mut());
                if chars.is_null() {
                    self.check();
                    return None;
                }
                let out = std::ffi::CStr::from_ptr(chars).to_string_lossy().into_owned();
                ((**self.0).v1_6.ReleaseStringUTFChars)(self.0, s, chars);
                Some(out)
            }
        }

        pub fn ints(&self, array: jobject) -> Vec<i32> {
            // SAFETY: `array` is an `int[]`.
            unsafe {
                let n = ((**self.0).v1_6.GetArrayLength)(self.0, array).max(0);
                let mut out = vec![0; n as usize];
                ((**self.0).v1_6.GetIntArrayRegion)(self.0, array, 0, n, out.as_mut_ptr());
                if self.check() { Vec::new() } else { out }
            }
        }
    }

    pub fn obj(l: jobject) -> jvalue {
        jvalue { l }
    }
    pub fn int(i: i32) -> jvalue {
        jvalue { i }
    }
    pub fn long(j: i64) -> jvalue {
        jvalue { j }
    }
}

/// `VibrationEffect.createOneShot(ms, amplitude)` for a motor at `level` (0–1), or `None` for a
/// motor that stays still.
fn one_shot(env: &jni::Env, ms: u32, level: f32) -> Option<jni_sys::jobject> {
    if level <= 0.0 {
        return None;
    }
    let amplitude = (level.clamp(0.0, 1.0) * 255.0).round().max(1.0) as i32;
    let class = env.class("android/os/VibrationEffect")?;
    let create = env.static_method(class, "createOneShot", "(JI)Landroid/os/VibrationEffect;")?;
    env.static_object(class, create, &[jni::long(ms.into()), jni::int(amplitude)])
}

/// `AudioAttributes` for a game (`USAGE_GAME`): the vibration counts as the game's, not as touch
/// feedback, which the system's own setting may silence.
fn game_attributes(env: &jni::Env) -> Option<jni_sys::jobject> {
    const USAGE_GAME: i32 = 14;
    let builders = env.class("android/media/AudioAttributes$Builder")?;
    let builder = env.new_object(builders, "()V", &[])?;
    let usage = env.method(builders, "setUsage", "(I)Landroid/media/AudioAttributes$Builder;")?;
    let builder = env.object(builder, usage, &[jni::int(USAGE_GAME)])?;
    let build = env.method(builders, "build", "()Landroid/media/AudioAttributes;")?;
    env.object(builder, build, &[])
}

/// `vibrator.vibrate(effect)` if it has a motor.
fn vibrate(env: &jni::Env, vibrator: jni_sys::jobject, effect: jni_sys::jobject) -> Option<()> {
    let class = env.class("android/os/Vibrator")?;
    let has = env.method(class, "hasVibrator", "()Z")?;
    if !env.boolean(vibrator, has) {
        return None;
    }
    if let Some(attributes) = game_attributes(env)
        && let Some(vibrate) = env.method(
            class,
            "vibrate",
            "(Landroid/os/VibrationEffect;Landroid/media/AudioAttributes;)V",
        )
        && env.void(vibrator, vibrate, &[jni::obj(effect), jni::obj(attributes)])
    {
        return Some(());
    }
    let vibrate = env.method(class, "vibrate", "(Landroid/os/VibrationEffect;)V")?;
    env.void(vibrator, vibrate, &[jni::obj(effect)]).then_some(())
}

/// The phone's own vibrator.
fn phone(env: &jni::Env, pulse: Pulse) -> Option<()> {
    let activity = ndk_context::android_context().context() as jni_sys::jobject;
    let context = env.class("android/content/Context")?;
    let service = env.method(context, "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;")?;
    let vibrator = env.object(activity, service, &[jni::obj(env.string("vibrator")?)])?;
    let effect = one_shot(env, pulse.ms, pulse.strong.max(pulse.weak))?;
    vibrate(env, vibrator, effect)
}

/// A controller's motors: each apart where Android 12's `VibratorManager` names them (the
/// first strong, the second weak), else its one vibrator.
fn controller(env: &jni::Env, device: i32, pulse: Pulse) -> Option<()> {
    let input = env.class("android/view/InputDevice")?;
    let get = env.static_method(input, "getDevice", "(I)Landroid/view/InputDevice;")?;
    let device = env.static_object(input, get, &[jni::int(device)])?;
    let managed = (|| {
        let manager_of = env.method(input, "getVibratorManager", "()Landroid/os/VibratorManager;")?;
        let manager = env.object(device, manager_of, &[])?;
        let managers = env.class("android/os/VibratorManager")?;
        let ids_of = env.method(managers, "getVibratorIds", "()[I")?;
        let ids = env.ints(env.object(manager, ids_of, &[])?);
        if ids.is_empty() {
            return None;
        }
        let combined = env.class("android/os/CombinedVibration")?;
        let start = env.static_method(
            combined,
            "startParallel",
            "()Landroid/os/CombinedVibration$ParallelCombination;",
        )?;
        let mut parallel = env.static_object(combined, start, &[])?;
        let parallels = env.class("android/os/CombinedVibration$ParallelCombination")?;
        let add = env.method(
            parallels,
            "addVibrator",
            "(ILandroid/os/VibrationEffect;)Landroid/os/CombinedVibration$ParallelCombination;",
        )?;
        let levels: Vec<f32> = if ids.len() == 1 {
            vec![pulse.strong.max(pulse.weak)]
        } else {
            vec![pulse.strong, pulse.weak]
        };
        let mut any = false;
        for (&id, &level) in ids.iter().zip(&levels) {
            if let Some(effect) = one_shot(env, pulse.ms, level) {
                parallel = env.object(parallel, add, &[jni::int(id), jni::obj(effect)])?;
                any = true;
            }
        }
        if !any {
            return None;
        }
        let combine = env.method(parallels, "combine", "()Landroid/os/CombinedVibration;")?;
        let vibration = env.object(parallel, combine, &[])?;
        let vibrate = env.method(managers, "vibrate", "(Landroid/os/CombinedVibration;)V")?;
        env.void(manager, vibrate, &[jni::obj(vibration)]).then_some(())
    })();
    if managed.is_some() {
        return managed;
    }
    // Before Android 12: one vibrator for the whole device.
    let vibrator_of = env.method(input, "getVibrator", "()Landroid/os/Vibrator;")?;
    let vibrator = env.object(device, vibrator_of, &[])?;
    let effect = one_shot(env, pulse.ms, pulse.strong.max(pulse.weak))?;
    vibrate(env, vibrator, effect)
}

/// A controller with no motors Android can drive (a Switch Pro Controller, most generic pads
/// over Bluetooth) vibrates the phone instead: the player still feels the press.
pub(crate) fn rumble(target: Target, pulse: Pulse) -> bool {
    let Some(env) = jni::Env::get() else { return false };
    env.frame(|env| {
        if target.touch {
            phone(env, pulse)
        } else {
            controller(env, target.id as u32 as i32, pulse).or_else(|| phone(env, pulse))
        }
    })
    .is_some()
}

/// The name Android gives input device `device` ("Xbox Wireless Controller"), if it has one.
pub fn device_name(device: i32) -> Option<String> {
    static NAMES: Mutex<Vec<(i32, String)>> = Mutex::new(Vec::new());
    if let Some((_, n)) = NAMES.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(d, _)| *d == device) {
        return Some(n.clone());
    }
    let env = jni::Env::get()?;
    let name = env.frame(|env| {
        let input = env.class("android/view/InputDevice")?;
        let get = env.static_method(input, "getDevice", "(I)Landroid/view/InputDevice;")?;
        let dev = env.static_object(input, get, &[jni::int(device)])?;
        let name_of = env.method(input, "getName", "()Ljava/lang/String;")?;
        env.text(env.object(dev, name_of, &[])?)
    })?;
    NAMES.lock().unwrap_or_else(|e| e.into_inner()).push((device, name.clone()));
    Some(name)
}

/// Pulses end on their own: each is a one-shot of the pulse's length.
pub(crate) fn stop(_: Target) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_axes_make_one_pad() {
        assert!(key(7, "Xbox Wireless Controller", BUTTON_A, true));
        assert!(!key(7, "Xbox Wireless Controller", 4, true)); // BACK: left to the system
        let mut axes = [0.0; AXES.len()];
        axes[1] = 1.0; // stick down
        axes[7] = -1.0; // hat up (AXIS_HAT_Y)
        motion(7, "Xbox Wireless Controller", axes);
        let pads = controllers(GamepadLayout::Auto);
        let pad = pads.iter().find(|c| c.name.starts_with("Xbox")).unwrap();
        assert!(pad.raw.a && pad.raw.up && pad.raw.ly == -1.0);
        assert_eq!(pad.kind, ControllerKind::Xbox);
        forget(7);
        assert!(controllers(GamepadLayout::Auto).iter().all(|c| !c.name.starts_with("Xbox")));
    }

    #[test]
    fn rx_ry_right_stick_fallback_and_switch_positional_detection() {
        assert!(key(8, "Nintendo Switch Pro Controller", BUTTON_A, true));
        let mut axes = [0.0; AXES.len()];
        axes[3] = 0.75; // AXIS_RX
        axes[4] = -0.5; // AXIS_RY (up)
        motion(8, "Nintendo Switch Pro Controller", axes);
        let pads = controllers(GamepadLayout::Auto);
        let pad = pads.iter().find(|c| c.id == 8).unwrap();
        assert_eq!(pad.kind, ControllerKind::SwitchPositional);
        assert_eq!((pad.raw.rx, pad.raw.ry), (0.75, 0.5));
        forget(8);
    }
}
