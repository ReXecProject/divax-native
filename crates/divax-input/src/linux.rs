//! Linux: gamepads straight from the kernel's evdev devices (`/dev/input/event*`).
//!
//! No library and no daemon: the kernel's drivers (hid-playstation, xpad, hid-nintendo,
//! hid-generic …) already name buttons by position (`BTN_SOUTH`, `BTN_EAST` …), which is what
//! [`RawGamepad`]'s `a`/`b`/`x`/`y` mean. Desktop systems give the logged-in user access to
//! game controllers (udev's `uaccess` tag), so no permissions need changing.
//!
//! Devices are read without blocking each time [`controllers`] is called; the folder is
//! scanned again for new ones at most once a second. Focus does not matter: input keeps coming
//! while another window is in front, so [`monitor_background`] has nothing to do.

use crate::{Controller, ControllerKind, RawGamepad, detect_kind};
use divax_core::GamepadLayout;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;

const BTN_SOUTH: u16 = 0x130;
const BTN_EAST: u16 = 0x131;
const BTN_NORTH: u16 = 0x133;
const BTN_WEST: u16 = 0x134;
const BTN_TL: u16 = 0x136;
const BTN_TR: u16 = 0x137;
const BTN_TL2: u16 = 0x138;
const BTN_TR2: u16 = 0x139;
const BTN_SELECT: u16 = 0x13a;
const BTN_START: u16 = 0x13b;
const BTN_THUMBL: u16 = 0x13d;
const BTN_THUMBR: u16 = 0x13e;
const BTN_DPAD_UP: u16 = 0x220;
const BTN_DPAD_DOWN: u16 = 0x221;
const BTN_DPAD_LEFT: u16 = 0x222;
const BTN_DPAD_RIGHT: u16 = 0x223;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_Z: u16 = 0x02;
const ABS_RX: u16 = 0x03;
const ABS_RY: u16 = 0x04;
const ABS_RZ: u16 = 0x05;
const ABS_HAT0X: u16 = 0x10;
const ABS_HAT0Y: u16 = 0x11;
const ABS_COUNT: usize = 0x40;

const KEY_COUNT: usize = 0x300;

const VENDOR_SONY: u16 = 0x054c;
const VENDOR_MICROSOFT: u16 = 0x045e;
const VENDOR_NINTENDO: u16 = 0x057e;

/// `struct input_event` on 64-bit Linux.
#[repr(C)]
#[derive(Clone, Copy)]
struct InputEvent {
    time: [i64; 2],
    kind: u16,
    code: u16,
    value: i32,
}

/// `struct input_absinfo`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

/// `struct input_id`.
#[repr(C)]
#[derive(Default)]
struct InputId {
    bus: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

// The ioctl numbers of <linux/input.h>: _IOC(READ, 'E', nr, size).
const fn ior(nr: u64, size: u64) -> u64 {
    (2 << 30) | (size << 16) | ((b'E' as u64) << 8) | nr
}
const EVIOCGID: u64 = ior(0x02, size_of::<InputId>() as u64);
const fn eviocgname(len: u64) -> u64 {
    ior(0x06, len)
}
const fn eviocgkey(len: u64) -> u64 {
    ior(0x18, len)
}
const fn eviocgbit(ev: u64, len: u64) -> u64 {
    ior(0x20 + ev, len)
}
const fn eviocgabs(abs: u64) -> u64 {
    ior(0x40 + abs, size_of::<AbsInfo>() as u64)
}

fn ioctl<T>(file: &File, request: u64, out: &mut T) -> bool {
    // SAFETY: each request reads at most `size_of::<T>()` bytes into `out`, as encoded in it.
    unsafe { libc::ioctl(file.as_raw_fd(), request as _, out as *mut T) >= 0 }
}

fn bit(bits: &[u8], n: usize) -> bool {
    bits.get(n / 8).is_some_and(|b| b >> (n % 8) & 1 != 0)
}

/// An open gamepad.
struct Pad {
    file: File,
    name: String,
    vendor: u16,
    keys: [bool; KEY_COUNT],
    abs: [i32; ABS_COUNT],
    info: [AbsInfo; ABS_COUNT],
}

impl Pad {
    /// Open `path` if it is a gamepad: it has a south button (or a joystick's first button) and
    /// sticks.
    fn open(path: &PathBuf) -> Option<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .ok()?;
        let mut key_bits = [0u8; KEY_COUNT / 8];
        let mut abs_bits = [0u8; ABS_COUNT / 8];
        if !ioctl(&file, eviocgbit(u64::from(EV_KEY), key_bits.len() as u64), &mut key_bits)
            || !ioctl(&file, eviocgbit(u64::from(EV_ABS), abs_bits.len() as u64), &mut abs_bits)
        {
            return None;
        }
        // BTN_SOUTH is BTN_GAMEPAD; plain joysticks start at BTN_JOYSTICK (0x120).
        let buttons = bit(&key_bits, usize::from(BTN_SOUTH)) || bit(&key_bits, 0x120);
        let sticks = bit(&abs_bits, usize::from(ABS_X)) && bit(&abs_bits, usize::from(ABS_Y));
        if !buttons || !sticks {
            return None;
        }
        let mut name = [0u8; 128];
        ioctl(&file, eviocgname(name.len() as u64), &mut name);
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        let mut id = InputId::default();
        ioctl(&file, EVIOCGID, &mut id);
        let mut pad = Pad {
            name: String::from_utf8_lossy(&name[..end]).into_owned(),
            vendor: id.vendor,
            keys: [false; KEY_COUNT],
            abs: [0; ABS_COUNT],
            info: [AbsInfo::default(); ABS_COUNT],
            file,
        };
        // What is held and where the sticks are right now, before any event arrives.
        let mut held = [0u8; KEY_COUNT / 8];
        if ioctl(&pad.file, eviocgkey(held.len() as u64), &mut held) {
            for (n, k) in pad.keys.iter_mut().enumerate() {
                *k = bit(&held, n);
            }
        }
        for n in 0..ABS_COUNT {
            if bit(&abs_bits, n) {
                let mut info = AbsInfo::default();
                if ioctl(&pad.file, eviocgabs(n as u64), &mut info) {
                    pad.abs[n] = info.value;
                    pad.info[n] = info;
                }
            }
        }
        Some(pad)
    }

    /// Take every event waiting. False once the device is gone.
    fn drain(&mut self) -> bool {
        let mut buffer = [0u8; size_of::<InputEvent>() * 64];
        loop {
            match self.file.read(&mut buffer) {
                Ok(0) => return false,
                Ok(n) => {
                    for chunk in buffer[..n].chunks_exact(size_of::<InputEvent>()) {
                        // SAFETY: the kernel writes whole `input_event`s; read unaligned.
                        let e: InputEvent =
                            unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast()) };
                        match e.kind {
                            EV_KEY if usize::from(e.code) < KEY_COUNT => {
                                self.keys[usize::from(e.code)] = e.value != 0;
                            }
                            EV_ABS if usize::from(e.code) < ABS_COUNT => {
                                self.abs[usize::from(e.code)] = e.value;
                            }
                            _ => {}
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                // ENODEV: unplugged.
                Err(_) => return false,
            }
        }
    }

    /// An axis as -1..1 (sticks) or 0..1 (triggers, whose minimum is 0).
    fn axis(&self, code: u16) -> f32 {
        let (v, i) = (self.abs[usize::from(code)], &self.info[usize::from(code)]);
        if i.maximum <= i.minimum {
            return 0.0;
        }
        let (min, max) = (i.minimum as f32, i.maximum as f32);
        if i.minimum >= 0 && matches!(code, ABS_Z | ABS_RZ) {
            return ((v as f32 - min) / (max - min)).clamp(0.0, 1.0);
        }
        let centre = (min + max) / 2.0;
        ((v as f32 - centre) / ((max - min) / 2.0)).clamp(-1.0, 1.0)
    }

    fn key(&self, code: u16) -> bool {
        self.keys[usize::from(code)]
    }

    fn raw(&self) -> RawGamepad {
        let (hat_x, hat_y) = (self.abs[usize::from(ABS_HAT0X)], self.abs[usize::from(ABS_HAT0Y)]);
        // xpad reports Xbox X and Y under their old names, BTN_X (= BTN_NORTH) and BTN_Y
        // (= BTN_WEST), which swaps the positions; every other driver is positional.
        let (west, north) = if self.vendor == VENDOR_MICROSOFT {
            (BTN_NORTH, BTN_WEST)
        } else {
            (BTN_WEST, BTN_NORTH)
        };
        let has_analog_triggers = self.info[usize::from(ABS_Z)].maximum > 0
            && self.info[usize::from(ABS_RZ)].maximum > 0
            && self.info[usize::from(ABS_Z)].minimum >= 0;
        let (lt, rt) = if has_analog_triggers {
            (self.axis(ABS_Z), self.axis(ABS_RZ))
        } else {
            (0.0, 0.0)
        };
        // With analog triggers, ABS_RX/RY are the right stick; on some generic pads without
        // them the right stick is ABS_Z/ABS_RZ.
        let (rx, ry) = if has_analog_triggers || self.info[usize::from(ABS_RX)].maximum > 0 {
            (self.axis(ABS_RX), self.axis(ABS_RY))
        } else {
            (self.axis(ABS_Z), self.axis(ABS_RZ))
        };
        RawGamepad {
            a: self.key(BTN_SOUTH),
            b: self.key(BTN_EAST),
            x: self.key(west),
            y: self.key(north),
            up: self.key(BTN_DPAD_UP) || hat_y < 0,
            down: self.key(BTN_DPAD_DOWN) || hat_y > 0,
            left: self.key(BTN_DPAD_LEFT) || hat_x < 0,
            right: self.key(BTN_DPAD_RIGHT) || hat_x > 0,
            left_shoulder: self.key(BTN_TL),
            right_shoulder: self.key(BTN_TR),
            left_trigger: if self.key(BTN_TL2) { 1.0 } else { lt },
            right_trigger: if self.key(BTN_TR2) { 1.0 } else { rt },
            menu: self.key(BTN_START),
            options: self.key(BTN_SELECT),
            left_stick_btn: self.key(BTN_THUMBL),
            right_stick_btn: self.key(BTN_THUMBR),
            touchpad_btn: false,
            // evdev's +y is down; RawGamepad's (GameController's) is up.
            lx: self.axis(ABS_X),
            ly: -self.axis(ABS_Y),
            rx,
            ry: -ry,
        }
    }

    fn kind(&self, layout: GamepadLayout) -> ControllerKind {
        if layout == GamepadLayout::Auto {
            match self.vendor {
                VENDOR_SONY => return ControllerKind::PlayStation,
                VENDOR_MICROSOFT => return ControllerKind::Xbox,
                // hid-nintendo reports by position, not by label.
                VENDOR_NINTENDO => return ControllerKind::SwitchPositional,
                _ => {}
            }
        }
        detect_kind(layout, Some(&self.name), None)
    }
}

struct Pads {
    open: HashMap<PathBuf, Pad>,
    /// Devices that are not gamepads or could not be opened, not tried again until they change.
    skipped: HashMap<PathBuf, std::time::SystemTime>,
    scanned: Option<Instant>,
}

static PADS: Mutex<Option<Pads>> = Mutex::new(None);

impl Pads {
    fn scan(&mut self) {
        if self.scanned.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return;
        }
        self.scanned = Some(Instant::now());
        let Ok(dir) = std::fs::read_dir("/dev/input") else {
            return;
        };
        for entry in dir.flatten() {
            let path = entry.path();
            let is_event = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("event"));
            if !is_event || self.open.contains_key(&path) {
                continue;
            }
            // A device node is replaced when a device is plugged in again; its time changes.
            let changed = entry.metadata().and_then(|m| m.modified()).ok();
            if changed.is_some() && self.skipped.get(&path) == changed.as_ref() {
                continue;
            }
            match Pad::open(&path) {
                Some(pad) => {
                    self.skipped.remove(&path);
                    self.open.insert(path, pad);
                }
                None => {
                    if let Some(t) = changed {
                        self.skipped.insert(path, t);
                    }
                }
            }
        }
    }
}

pub fn monitor_background() {}

pub fn controllers(layout: GamepadLayout) -> Vec<Controller> {
    let mut guard = PADS.lock().unwrap_or_else(|e| e.into_inner());
    let pads = guard.get_or_insert_with(|| Pads {
        open: HashMap::new(),
        skipped: HashMap::new(),
        scanned: None,
    });
    pads.scan();
    pads.open.retain(|_, pad| pad.drain());
    let mut list: Vec<(&PathBuf, &Pad)> = pads.open.iter().collect();
    list.sort_by(|a, b| a.0.cmp(b.0));
    list.into_iter()
        .map(|(_, pad)| Controller {
            name: pad.name.clone(),
            kind: pad.kind(layout),
            raw: pad.raw(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers_match_the_kernel_headers() {
        // Values from <linux/input.h> on x86-64.
        assert_eq!(EVIOCGID, 0x8008_4502);
        assert_eq!(eviocgname(128), 0x8080_4506);
        assert_eq!(eviocgabs(0), 0x8018_4540);
        assert_eq!(eviocgbit(u64::from(EV_KEY), 96), 0x8060_4521);
        assert_eq!(size_of::<InputEvent>(), 24);
    }
}
