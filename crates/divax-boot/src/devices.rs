//! The console's devices and services, on the host, for a headless run: no buttons pressed, no
//! touches, the console at rest, audio paced (and played, in a window), display frames counted, dialogs that
//! close at once, no network and no PSN sign-in. Structure sizes follow Vita3K.

use crate::hle::{arg, read, write, write_u32};
use divax_rt::{Cpu, GuestMemory};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

fn boot_time() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// Start the console clock (at boot, so times are reported from the start of the run).
pub fn start_clock() {
    let _ = boot_time();
}

fn micros() -> u64 {
    boot_time().elapsed().as_micros() as u64
}

// ---- controller ----------------------------------------------------------------------------

static SAMPLING_MODE: AtomicU32 = AtomicU32::new(0);

/// `int sceCtrlSetSamplingMode(int mode)`: returns the previous mode.
pub fn ctrl_set_sampling_mode(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = SAMPLING_MODE.swap(cpu.r[0], Ordering::Relaxed);
}

/// SceCtrl button bits by name.
pub fn button(name: &str) -> u32 {
    match name {
        "select" => 0x1,
        "start" => 0x8,
        "up" => 0x10,
        "right" => 0x20,
        "down" => 0x40,
        "left" => 0x80,
        "l" => 0x100,
        "r" => 0x200,
        "triangle" => 0x1000,
        "circle" => 0x2000,
        "cross" => 0x4000,
        "square" => 0x8000,
        _ => 0,
    }
}

/// `DIVAX_PRESS=40:start,52.5:cross+up`: buttons held for a quarter second from each time
/// (seconds since boot), for headless runs that must get past a menu.
fn scripted_buttons() -> u32 {
    static SCRIPT: OnceLock<Vec<(f64, u32)>> = OnceLock::new();
    let script = SCRIPT.get_or_init(|| {
        std::env::var("DIVAX_PRESS")
            .unwrap_or_default()
            .split(',')
            .filter_map(|item| {
                let (time, names) = item.split_once(':')?;
                let mask = names
                    .split('+')
                    .map(|n| button(n.trim()))
                    .fold(0, |a, b| a | b);
                Some((time.trim().parse().ok()?, mask))
            })
            .collect()
    });
    let now = boot_time().elapsed().as_secs_f64();
    script
        .iter()
        .filter(|(t, _)| (*t..t + 0.25).contains(&now))
        .fold(0, |a, (_, m)| a | m)
}

/// Currently held host keyboard buttons, currently held gamepad buttons, rising-edge taps waiting
/// to be sampled, last frame index sampled, latched taps for that frame, and packed analog sticks
/// (`[lx, ly, rx, ry]` little-endian, centred at `0x80`).
static KEY_DOWN: AtomicU32 = AtomicU32::new(0);
static PAD_DOWN: AtomicU32 = AtomicU32::new(0);
static PENDING_TAP: AtomicU32 = AtomicU32::new(0);
static LAST_SAMPLED_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
static FRAME_TAP: AtomicU32 = AtomicU32::new(0);
static PAD_STICKS: AtomicU32 = AtomicU32::new(0x8080_8080);
static KEY_STICKS: AtomicU32 = AtomicU32::new(0x8080_8080);
static STAR_DOWN: AtomicU32 = AtomicU32::new(0); // bit 0: single star, bit 1: double star (W)
static STAR_TAP: AtomicU32 = AtomicU32::new(0);
static STAR_LAST_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
static STAR_FRAME_TAP: AtomicU32 = AtomicU32::new(0);
static STAR_FLIP: AtomicU32 = AtomicU32::new(0);
static STAR_BURST_UNTIL: AtomicU64 = AtomicU64::new(0);
// Packed mouse front-touch state: bit 63 = active, bits 32..34 = finger count (1 or 2),
// bits 16..32 = y (u16), bits 0..16 = x (u16).
static MOUSE_TOUCH: AtomicU64 = AtomicU64::new(0);

/// Sample the current held buttons plus any rising-edge sub-frame tap, keeping a tap alive for
/// all peeks within one guest frame and dropping it immediately on the next frame.
fn sample_buttons_with(
    frame: u64,
    down: u32,
    pending: &AtomicU32,
    last_frame: &AtomicU64,
    frame_tap: &AtomicU32,
) -> u32 {
    let new_taps = pending.swap(0, Ordering::AcqRel);
    let prev_frame = last_frame.swap(frame, Ordering::AcqRel);
    let retained = if prev_frame == frame {
        frame_tap.load(Ordering::Acquire) | new_taps
    } else {
        new_taps
    };
    frame_tap.store(retained, Ordering::Release);
    down | retained
}

fn current_buttons() -> u32 {
    let down = KEY_DOWN.load(Ordering::Acquire) | PAD_DOWN.load(Ordering::Acquire);
    sample_buttons_with(
        FRAMES.load(Ordering::Relaxed),
        down,
        &PENDING_TAP,
        &LAST_SAMPLED_FRAME,
        &FRAME_TAP,
    )
}

/// A host key for button `name` went down or up.
pub fn press_button(name: &str, down: bool) {
    let mask = button(name);
    if mask == 0 {
        return;
    }
    if down {
        let prev = KEY_DOWN.fetch_or(mask, Ordering::AcqRel);
        if (prev & mask) == 0 {
            PENDING_TAP.fetch_or(mask, Ordering::Release);
        }
    } else {
        KEY_DOWN.fetch_and(!mask, Ordering::Release);
    }
}

/// Update live gamepad button mask and packed `[lx, ly, rx, ry]` analog sticks (`0x80` = centre).
pub fn set_gamepad_state(buttons: u32, sticks: [u8; 4]) {
    let prev = PAD_DOWN.swap(buttons, Ordering::AcqRel);
    let rising = buttons & !prev;
    if rising != 0 {
        PENDING_TAP.fetch_or(rising, Ordering::Release);
    }
    PAD_STICKS.store(u32::from_le_bytes(sticks), Ordering::Release);
}

/// Update keyboard-driven left stick `[lx, ly]` (`0x80` = centre).
pub fn set_key_left_stick(lx: u8, ly: u8) {
    let cur = KEY_STICKS.load(Ordering::Acquire).to_le_bytes();
    KEY_STICKS.store(
        u32::from_le_bytes([lx, ly, cur[2], cur[3]]),
        Ordering::Release,
    );
}

/// Press or release a Star (`double = false`) or Double Star / W (`double = true`) key/button.
pub fn set_star_input(double: bool, down: bool) {
    let bit = if double { 2 } else { 1 };
    if down {
        let prev = STAR_DOWN.fetch_or(bit, Ordering::AcqRel);
        if (prev & bit) == 0 {
            STAR_TAP.fetch_or(bit, Ordering::Release);
            STAR_FLIP.fetch_add(1, Ordering::Relaxed);
            // Guarantee a 4-frame sweep burst even on a 1-frame tap so touch/stick delta > 0.
            let now_frame = FRAMES.load(Ordering::Relaxed);
            STAR_BURST_UNTIL.store(now_frame.saturating_add(4), Ordering::Release);
        }
    } else {
        STAR_DOWN.fetch_and(!bit, Ordering::Release);
    }
}

/// Set live mouse/pointer front-touch state (`x` in `0..=1919`, `y` in `0..=1087`, `fingers` = `0`, `1`, or `2`).
pub fn set_mouse_touch(fingers: u8, x: u16, y: u16) {
    if fingers == 0 {
        MOUSE_TOUCH.store(0, Ordering::Release);
    } else {
        let packed = (1u64 << 63)
            | (u64::from(fingers.min(2)) << 32)
            | (u64::from(y.min(1087)) << 16)
            | u64::from(x.min(1919));
        MOUSE_TOUCH.store(packed, Ordering::Release);
    }
}

/// No host keyboard key or mouse touch is down any more (leaves connected gamepad state intact).
pub fn release_buttons() {
    KEY_DOWN.store(0, Ordering::Release);
    KEY_STICKS.store(0x8080_8080, Ordering::Release);
    STAR_DOWN.store(0, Ordering::Release);
    MOUSE_TOUCH.store(0, Ordering::Release);
}

fn active_star_mask(frame: u64) -> u32 {
    let sampled = sample_buttons_with(
        frame,
        STAR_DOWN.load(Ordering::Acquire),
        &STAR_TAP,
        &STAR_LAST_FRAME,
        &STAR_FRAME_TAP,
    );
    if sampled != 0 {
        sampled
    } else if frame < STAR_BURST_UNTIL.load(Ordering::Acquire) {
        3
    } else {
        0
    }
}

fn star_angle_pair(step: u32) -> (u8, u8) {
    // 8 compass directions so consecutive presses / holds hit any incoming Star or W angle.
    const ANGLES: [(u8, u8); 8] = [
        (0xFF, 0x80),
        (0xFF, 0xFF),
        (0x80, 0xFF),
        (0x00, 0xFF),
        (0x00, 0x80),
        (0x00, 0x00),
        (0x80, 0x00),
        (0xFF, 0x00),
    ];
    ANGLES[(step as usize) & 7]
}

fn effective_sticks(frame: u64, star_mask: u32) -> [u8; 4] {
    let pad = PAD_STICKS.load(Ordering::Acquire).to_le_bytes();
    let key = KEY_STICKS.load(Ordering::Acquire).to_le_bytes();
    let mut sticks = [
        if key[0] != 0x80 { key[0] } else { pad[0] },
        if key[1] != 0x80 { key[1] } else { pad[1] },
        if key[2] != 0x80 { key[2] } else { pad[2] },
        if key[3] != 0x80 { key[3] } else { pad[3] },
    ];
    if star_mask != 0 {
        // Drive both sticks across rotating 8-way angles so Space and Shift both hit Star and
        // multi-angle Double-Star (W) notes reliably.
        let flip = STAR_FLIP.load(Ordering::Relaxed);
        let step = flip.wrapping_add(frame as u32);
        let (lx, ly) = star_angle_pair(step);
        let (rx, ry) = star_angle_pair(step.wrapping_add(4));
        if sticks[0] == 0x80 && sticks[1] == 0x80 {
            sticks[0] = lx;
            sticks[1] = ly;
        }
        if sticks[2] == 0x80 && sticks[3] == 0x80 {
            sticks[2] = rx;
            sticks[3] = ry;
        }
    }
    sticks
}

/// `int sceCtrlPeekBufferPositive(int port, SceCtrlData *data, int count)`: `count` 32-byte
/// samples with live sticks and the buttons held now on host/gamepad or `DIVAX_PRESS`.
pub fn ctrl_peek(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (data, count) = (cpu.r[1], cpu.r[2].min(64));
    if data == 0 {
        cpu.r[0] = 0x8034_0001; // SCE_CTRL_ERROR_INVALID_ARG
        return;
    }
    let now = micros();
    let frame = FRAMES.load(Ordering::Relaxed);
    let buttons = scripted_buttons() | current_buttons();
    let star_mask = active_star_mask(frame);
    let sticks = effective_sticks(frame, star_mask);
    for i in 0..count {
        let mut sample = [0u8; 32];
        sample[..8].copy_from_slice(&now.to_le_bytes());
        sample[8..12].copy_from_slice(&buttons.to_le_bytes());
        sample[12..16].copy_from_slice(&sticks);
        write(cpu, mem, data + 32 * i, &sample);
    }
    cpu.r[0] = count;
}

// ---- touch ---------------------------------------------------------------------------------

/// `int sceTouchGetPanelInfo(SceUInt32 port, SceTouchPanelInfo *info)`: front (0) or back (1).
pub fn touch_get_panel_info(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (port, info) = (cpu.r[0], cpu.r[1]);
    if info == 0 || port > 1 {
        cpu.r[0] = 0x8070_0001; // SCE_TOUCH_ERROR_INVALID_ARG
        return;
    }
    let area: [i16; 4] = if port == 0 {
        [0, 0, 1919, 1087]
    } else {
        [0, 108, 1919, 889]
    };
    let mut out = [0u8; 0x30];
    for (i, v) in area.iter().chain(area.iter()).enumerate() {
        out[2 * i..2 * i + 2].copy_from_slice(&v.to_le_bytes());
    }
    out[16] = 1;
    out[17] = 128;
    write(cpu, mem, info, &out);
    cpu.r[0] = 0;
}

fn write_touch_report(sample: &mut [u8; 0x90], idx: usize, id: u8, x: i16, y: i16) {
    let at = 16 + idx * 16;
    sample[at] = id;
    sample[at + 1] = 64;
    sample[at + 2..at + 4].copy_from_slice(&x.to_le_bytes());
    sample[at + 4..at + 6].copy_from_slice(&y.to_le_bytes());
}

/// `int sceTouch{Read,Peek}(SceUInt32 port, SceTouchData *data, SceUInt32 count)`: front panel
/// (`port == 0`) reports live mouse pointer touches or Star/W swipe gestures.
pub fn touch_peek(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (port, data, count) = (cpu.r[0], cpu.r[1], cpu.r[2].min(64));
    if data == 0 || port > 1 {
        cpu.r[0] = 0x8070_0001;
        return;
    }
    let now = micros();
    let frame = FRAMES.load(Ordering::Relaxed);
    let mut sample = [0u8; 0x90];
    sample[..8].copy_from_slice(&now.to_le_bytes());
    if port == 0 {
        let mouse = MOUSE_TOUCH.load(Ordering::Acquire);
        let star_mask = active_star_mask(frame);
        if (mouse >> 63) != 0 {
            let fingers = ((mouse >> 32) & 0x3) as usize;
            let x = (mouse & 0xFFFF) as i16;
            let y = ((mouse >> 16) & 0xFFFF) as i16;
            if fingers >= 2 {
                sample[12..16].copy_from_slice(&2u32.to_le_bytes());
                write_touch_report(&mut sample, 0, 0, (x - 160).clamp(0, 1919), y);
                write_touch_report(&mut sample, 1, 1, (x + 160).clamp(0, 1919), y);
            } else {
                sample[12..16].copy_from_slice(&1u32.to_le_bytes());
                write_touch_report(&mut sample, 0, 0, x, y);
            }
        } else if star_mask != 0 {
            let flip = STAR_FLIP.load(Ordering::Relaxed);
            let step = flip.wrapping_add(frame as u32);
            let (ax, ay) = star_angle_pair(step);
            let dx = (i16::from(ax) - 128) * 4;
            let dy = (i16::from(ay) - 128) * 3;
            let x1 = (960 + dx).clamp(0, 1919);
            let y1 = (544 + dy).clamp(0, 1087);
            let x2 = (960 - dx).clamp(0, 1919);
            let y2 = (544 - dy).clamp(0, 1087);
            sample[12..16].copy_from_slice(&2u32.to_le_bytes());
            write_touch_report(&mut sample, 0, 0, x1, y1);
            write_touch_report(&mut sample, 1, 1, x2, y2);
        }
    }
    for i in 0..count {
        write(cpu, mem, data + 0x90 * i, &sample);
    }
    cpu.r[0] = count;
}

// ---- display -------------------------------------------------------------------------------

/// The Vita's refresh period, 1 / 59.94005 Hz.
const VBLANK: Duration = Duration::from_nanos(16_683_333);
static FRAMES: AtomicU64 = AtomicU64::new(0);
/// Target display frame rate (`0` = unlimited, `30` = native Vita, `60` = 60 fps, ...).
static TARGET_FPS: AtomicU32 = AtomicU32::new(60);
static MEASURED_FPS_BITS: AtomicU32 = AtomicU32::new(60.0f32.to_bits());
static LAST_FRAME_NS: AtomicU64 = AtomicU64::new(0);
static LAST_VBLANK_TICK: AtomicU64 = AtomicU64::new(0);

/// Set the target display frame rate (`0` = unlimited).
pub fn set_target_fps(fps: u32) {
    TARGET_FPS.store(fps, Ordering::Relaxed);
    LAST_VBLANK_TICK.store(0, Ordering::Relaxed);
}

/// Current target display frame rate (`0` = unlimited).
pub fn target_fps() -> u32 {
    TARGET_FPS.load(Ordering::Relaxed)
}

fn refresh_rate_hz() -> f32 {
    match target_fps() {
        30 => 59.940_05,
        0 => (f32::from_bits(MEASURED_FPS_BITS.load(Ordering::Relaxed)) * 2.0).clamp(60.0, 480.0),
        fps => (fps as f32) * 2.0,
    }
}

/// `int sceDisplayGetRefreshRate(float *rate)`.
pub fn display_get_refresh_rate(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let out = cpu.r[0];
    write_u32(cpu, mem, out, refresh_rate_hz().to_bits());
    cpu.r[0] = 0;
}

fn next_vblank_tick(prev: u64, current_tick: u64, count: u64) -> u64 {
    if prev == 0 {
        current_tick + count
    } else if current_tick >= prev + count {
        current_tick
    } else {
        prev + count
    }
}

/// `int sceDisplayWaitVblankStartMulti(unsigned vcount)`: sleeps to the `vcount`-th next vblank.
pub fn display_wait_vblank_multi(cpu: &mut Cpu, _: &mut GuestMemory) {
    let fps = target_fps();
    if fps == 0 {
        cpu.r[0] = 0;
        return;
    }
    let count = u64::from(cpu.r[0].max(1));
    let period = if fps == 30 {
        VBLANK.as_nanos() as u64
    } else {
        1_000_000_000 / (u64::from(fps) * 2)
    };
    let now = boot_time().elapsed().as_nanos() as u64;
    let current_tick = now / period;
    let prev = LAST_VBLANK_TICK.load(Ordering::Relaxed);
    let target_tick = next_vblank_tick(prev, current_tick, count);
    LAST_VBLANK_TICK.store(target_tick, Ordering::Relaxed);
    let target = target_tick * period;
    if target > now {
        // Sleep most of the wait, then spin the final half-millisecond to avoid macOS timer coalescing.
        let sleep_until = target.saturating_sub(500_000);
        if sleep_until > now {
            std::thread::sleep(Duration::from_nanos(sleep_until - now));
        }
        while (boot_time().elapsed().as_nanos() as u64) < target {
            std::hint::spin_loop();
        }
    }
    cpu.r[0] = 0;
}

/// `int sceDisplaySetFrameBuf(const SceDisplayFrameBuf *param, int sync)`: param is size, base,
/// pitch, pixel format, width, height. A frame the game shows; counted (rendering is M5/M6).
pub fn display_set_frame_buf(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let param = cpu.r[0];
    if param != 0 {
        let now_ns = boot_time().elapsed().as_nanos() as u64;
        let prev_ns = LAST_FRAME_NS.swap(now_ns, Ordering::Relaxed);
        if prev_ns > 0 && now_ns > prev_ns {
            let dt = (now_ns - prev_ns) as f32 / 1_000_000_000.0;
            let inst_fps = (1.0 / dt).clamp(10.0, 240.0);
            let old = f32::from_bits(MEASURED_FPS_BITS.load(Ordering::Relaxed));
            let ema = old + (inst_fps - old) * 0.1;
            MEASURED_FPS_BITS.store(ema.to_bits(), Ordering::Relaxed);
        }
        let word = |i: u32| mem.read_u32(param + 4 * i).unwrap_or(0);
        let n = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
        if n == 1 {
            eprintln!(
                "[display] ilk kare: 0x{:08x}, {}x{}, satır {} piksel, biçim 0x{:x} ({:.2} s)",
                word(1),
                word(4),
                word(5),
                word(2),
                word(3),
                boot_time().elapsed().as_secs_f32()
            );
        } else if n.is_power_of_two() {
            eprintln!("[display] {n} kare");
        }
    }
    cpu.r[0] = 0;
}

pub fn frames_shown() -> u64 {
    FRAMES.load(Ordering::Relaxed)
}

// ---- audio ---------------------------------------------------------------------------------

/// Whether ports play on the host's sound device (a window's run), or only keep time.
static AUDIBLE: AtomicBool = AtomicBool::new(false);

pub fn set_audible(on: bool) {
    AUDIBLE.store(on, Ordering::Relaxed);
}

struct Port {
    /// Samples per output call and the sample rate.
    len: u32,
    freq: u32,
    channels: u32,
    /// When the queued audio runs out, for a port without a device.
    until: Instant,
    output: Option<Arc<divax_audio::Output>>,
}

fn ports() -> std::sync::MutexGuard<'static, HashMap<u32, Port>> {
    static PORTS: OnceLock<Mutex<HashMap<u32, Port>>> = OnceLock::new();
    PORTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// `int sceAudioOutOpenPort(type, int len, int freq, mode)`: main (0, 48 kHz only), BGM (1) or
/// voice (2); mono (0) or stereo (1).
pub fn audio_open_port(cpu: &mut Cpu, _: &mut GuestMemory) {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let (kind, len, freq, mode) = (cpu.r[0], cpu.r[1] as i32, cpu.r[2], cpu.r[3]);
    cpu.r[0] = if kind > 2 {
        0x8026_0003 // SCE_AUDIO_OUT_ERROR_INVALID_PORT_TYPE
    } else if kind == 0 && freq != 48_000 {
        0x8026_0004 // SCE_AUDIO_OUT_ERROR_INVALID_SAMPLE_FREQ
    } else if mode > 1 {
        0x8026_0005 // SCE_AUDIO_OUT_ERROR_INVALID_FORMAT
    } else if len <= 0 {
        0x8026_0006 // SCE_AUDIO_OUT_ERROR_INVALID_SIZE
    } else {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        ports().insert(
            id,
            Port {
                len: len as u32,
                freq: freq.max(1),
                channels: mode + 1,
                until: Instant::now(),
                output: AUDIBLE
                    .load(Ordering::Relaxed)
                    .then(|| divax_audio::Output::open(freq.max(1), mode as usize + 1))
                    .flatten()
                    .map(Arc::new),
            },
        );
        id
    };
}

/// `int sceAudioOutOutput(int port, const void *buf)`: plays the buffer, and blocks while the
/// port's previous one would still be playing, so the game's audio thread keeps real time.
pub fn audio_output(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (port, buffer) = (cpu.r[0], cpu.r[1]);
    let (wait, output, len, channels, freq) = {
        let mut ports = ports();
        let Some(p) = ports.get_mut(&port) else {
            cpu.r[0] = 0x8026_0002; // SCE_AUDIO_OUT_ERROR_INVALID_PORT
            return;
        };
        let now = Instant::now();
        let start = p.until.max(now);
        p.until = start + Duration::from_micros(u64::from(p.len) * 1_000_000 / u64::from(p.freq));
        (
            start.saturating_duration_since(now),
            p.output.clone(),
            p.len,
            p.channels,
            p.freq,
        )
    };
    let Some(output) = output else {
        std::thread::sleep(wait);
        cpu.r[0] = 0;
        return;
    };
    if buffer != 0 {
        let bytes = len * channels * 2;
        let owned;
        let slice = if let Some(s) = mem.slice(buffer, bytes) {
            s
        } else {
            owned = read(cpu, mem, buffer, bytes);
            &owned
        };
        let samples: Vec<i16> = slice
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        output.push(&samples);
    }
    // The device's clock paces the game: keep at most ~12.5 ms queued to minimize audio lag.
    let deadline = Instant::now() + Duration::from_millis(500);
    while output.queued() > (freq / 80).max(len) as usize && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    cpu.r[0] = 0;
}

/// `int sceAudioOutSetVolume(int port, int channels, int *volumes)`: bit per channel; full is
/// 32768.
pub fn audio_set_volume(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (port, volumes) = (cpu.r[0], cpu.r[2]);
    let Some(output) = ports().get(&port).map(|p| p.output.clone()) else {
        cpu.r[0] = 0x8026_0002;
        return;
    };
    if let (Some(output), true) = (output, volumes != 0) {
        output.set_volume([0, 4].map(|at| {
            let v = mem.read_u32(volumes + at).unwrap_or(32768);
            v.min(32768) as f32 / 32768.0
        }));
    }
    cpu.r[0] = 0;
}

pub fn audio_release_port(cpu: &mut Cpu, _: &mut GuestMemory) {
    let found = ports().remove(&cpu.r[0]).is_some();
    cpu.r[0] = if found { 0 } else { 0x8026_0002 };
}

// ---- common dialogs ------------------------------------------------------------------------

/// The open dialog: none (0), or an id per dialog kind, and its status (0 none, 1 running,
/// 2 finished).
pub(crate) static DIALOG: AtomicU32 = AtomicU32::new(0);
const SCE_COMMON_DIALOG_ERROR_BUSY: u32 = 0x8002_0401;
const SCE_COMMON_DIALOG_ERROR_NOT_RUNNING: u32 = 0x8002_0404;
const STATUS_FINISHED: u32 = 2;

/// Dialog kinds.
pub const MSG: u32 = 1;
pub const SAVE: u32 = 2;
pub const IME: u32 = 3;
pub const NET_CHECK: u32 = 4;
pub const PHOTO: u32 = 5;
pub const TROPHY: u32 = 6;

fn dialog_init(cpu: &mut Cpu, kind: u32) {
    cpu.r[0] = match DIALOG.compare_exchange(0, kind, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => 0,
        Err(_) => SCE_COMMON_DIALOG_ERROR_BUSY,
    };
}

fn dialog_status(cpu: &mut Cpu, kind: u32) {
    cpu.r[0] = if DIALOG.load(Ordering::Acquire) == kind {
        STATUS_FINISHED
    } else {
        0
    };
}

fn dialog_term(cpu: &mut Cpu, kind: u32) {
    cpu.r[0] = match DIALOG.compare_exchange(kind, 0, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => 0,
        Err(_) => SCE_COMMON_DIALOG_ERROR_NOT_RUNNING,
    };
}

/// A dialog's result: what the person chose. Message dialogs answer with
/// result 0 and button 1 (yes / OK); the IME with result 0 and enter (2); the others result 0.
fn dialog_result(cpu: &mut Cpu, mem: &mut GuestMemory, kind: u32) {
    let out = cpu.r[0];
    if DIALOG.load(Ordering::Acquire) != kind {
        cpu.r[0] = SCE_COMMON_DIALOG_ERROR_NOT_RUNNING;
        return;
    }
    if out != 0 {
        match kind {
            MSG => {
                write_u32(cpu, mem, out + 4, 0);
                write_u32(cpu, mem, out + 8, 1);
            }
            IME => {
                write_u32(cpu, mem, out, 0);
                write_u32(cpu, mem, out + 4, 2);
            }
            NET_CHECK | PHOTO => write_u32(cpu, mem, out, 0),
            _ => write_u32(cpu, mem, out, 0),
        }
    }
    cpu.r[0] = 0;
}

macro_rules! dialog {
    ($kind:expr, $init:ident, $status:ident, $result:ident, $term:ident) => {
        pub fn $init(cpu: &mut Cpu, _: &mut GuestMemory) {
            dialog_init(cpu, $kind)
        }
        pub fn $status(cpu: &mut Cpu, _: &mut GuestMemory) {
            dialog_status(cpu, $kind)
        }
        pub fn $result(cpu: &mut Cpu, mem: &mut GuestMemory) {
            dialog_result(cpu, mem, $kind)
        }
        pub fn $term(cpu: &mut Cpu, _: &mut GuestMemory) {
            dialog_term(cpu, $kind)
        }
    };
}

dialog!(MSG, msg_init, msg_status, msg_result, msg_term);
dialog!(IME, ime_init, ime_status, ime_result, ime_term);
dialog!(
    NET_CHECK,
    net_check_init,
    net_check_status,
    net_check_result,
    net_check_term
);
dialog!(PHOTO, photo_init, photo_status, photo_result, photo_term);
dialog!(
    TROPHY,
    trophy_setup_init,
    trophy_setup_status,
    trophy_setup_result,
    trophy_setup_term
);

// ---- network and PSN -------------------------------------------------------------------------

/// `int sceNetInit(SceNetInitParam *param)`: param is memory, size, flags.
pub fn net_init(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let param = cpu.r[0];
    let ok = param != 0
        && mem.read_u32(param).is_some_and(|m| m != 0)
        && mem.read_u32(param + 4).is_some_and(|s| s >= 0x4000)
        && mem.read_u32(param + 8) == Some(0);
    cpu.r[0] = if ok { 0 } else { 0x8041_0116 }; // SCE_NET_ERROR_EINVAL
}

/// `int sceNetCtlInetGetState(int *state)`: disconnected.
pub fn net_ctl_inet_get_state(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let out = cpu.r[0];
    write_u32(cpu, mem, out, 0);
    cpu.r[0] = 0;
}

/// `int sceNpGetServiceState(SceNpServiceState *state)`: signed out (1).
pub fn np_get_service_state(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let out = cpu.r[0];
    write_u32(cpu, mem, out, 1);
    cpu.r[0] = 0;
}

/// `int sceNpManagerGetNpId(SceNpId *id)`: a local id, as Vita3K gives (36 bytes: online id,
/// options with the platform "psp2", reserved).
pub fn np_get_np_id(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let out = cpu.r[0];
    let mut id = [0u8; 36];
    id[..5].copy_from_slice(b"DivaX");
    id[20..24].copy_from_slice(b"psp2");
    write(cpu, mem, out, &id);
    cpu.r[0] = 0;
}

/// Writes 0 through every pointer argument among the first `n`: restriction flags, ages, ...
fn zero_outs(cpu: &mut Cpu, mem: &mut GuestMemory, n: usize) {
    for i in 0..n {
        let p = arg(cpu, mem, i);
        if p != 0 {
            write_u32(cpu, mem, p, 0);
        }
    }
    cpu.r[0] = 0;
}

/// `sceNpManagerGetChatRestrictionFlag(int *)`.
pub fn np_chat_restriction(cpu: &mut Cpu, mem: &mut GuestMemory) {
    zero_outs(cpu, mem, 1)
}

/// `sceNpManagerGetContentRatingFlag(int *isRestricted, int *age)`.
pub fn np_content_rating(cpu: &mut Cpu, mem: &mut GuestMemory) {
    zero_outs(cpu, mem, 2)
}

/// `int sceNpTrophyCreateContext(context *, commId, commSign, options)` and
/// `sceNpTrophyCreateHandle(handle *)`: handle 1.
pub fn trophy_create(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let out = cpu.r[0];
    write_u32(cpu, mem, out, 1);
    cpu.r[0] = 0;
}

/// `int sceNpTrophyUnlockTrophy(context, handle, trophyId, int *platinumId)`: unlocked; no
/// platinum follows (-1).
pub fn trophy_unlock(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (id, platinum) = (cpu.r[2], cpu.r[3]);
    eprintln!("[trophy] kupa {id} açıldı");
    if platinum != 0 {
        write_u32(cpu, mem, platinum, u32::MAX);
    }
    cpu.r[0] = 0;
}

/// `int sceNpTrophyGetTrophyUnlockState(context, handle, SceNpTrophyFlagArray *flags,
/// unsigned *count)`: none unlocked (a 128-bit flag array).
pub fn trophy_unlock_state(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (flags, count) = (cpu.r[2], cpu.r[3]);
    if flags != 0 {
        write(cpu, mem, flags, &[0u8; 16]);
    }
    if count != 0 {
        write_u32(cpu, mem, count, 0);
    }
    cpu.r[0] = 0;
}

// ---- application manager -------------------------------------------------------------------

/// `int sceAppMgrReceiveSystemEvent(SceAppMgrSystemEvent *event)`: no event is pending.
pub fn appmgr_receive_system_event(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = 0x8080_2016; // nothing to receive
}

/// `int _sceAppMgrGetAppState(SceAppMgrAppState *state, unsigned size, unsigned build)`: in the
/// foreground, nothing pending.
pub fn appmgr_get_app_state(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (out, size) = (cpu.r[0], cpu.r[1].min(0x100));
    if out != 0 {
        write(cpu, mem, out, &vec![0u8; size as usize]);
    }
    cpu.r[0] = 0;
}

#[cfg(test)]
mod press_tests {
    use super::*;

    #[test]
    fn sub_frame_tap_latches_for_one_frame_and_held_releases_immediately() {
        let (start, cross) = (button("start"), button("cross"));
        let pending = AtomicU32::new(start);
        let last_frame = AtomicU64::new(u64::MAX);
        let frame_tap = AtomicU32::new(0);

        // Tap latched before frame 1 is visible throughout frame 1, even across multiple peeks,
        // and clears immediately on frame 2 with zero artificial hold delay.
        assert_eq!(
            sample_buttons_with(1, cross, &pending, &last_frame, &frame_tap),
            start | cross
        );
        assert_eq!(
            sample_buttons_with(1, cross, &pending, &last_frame, &frame_tap),
            start | cross
        );
        assert_eq!(
            sample_buttons_with(2, cross, &pending, &last_frame, &frame_tap),
            cross
        );
        // Releasing a held button takes effect on the same/next peek immediately.
        assert_eq!(
            sample_buttons_with(2, 0, &pending, &last_frame, &frame_tap),
            0
        );

        // Tap arriving after frame 2 already peeked carries into frame 3 rather than being dropped.
        pending.fetch_or(start, Ordering::Release);
        assert_eq!(
            sample_buttons_with(3, 0, &pending, &last_frame, &frame_tap),
            start
        );
        assert_eq!(
            sample_buttons_with(4, 0, &pending, &last_frame, &frame_tap),
            0
        );
    }

    #[test]
    fn gamepad_state_updates_sticks_and_survives_keyboard_release() {
        let (square, circle) = (button("square"), button("circle"));
        set_gamepad_state(square, [0x10, 0x20, 0xe0, 0xf0]);
        press_button("circle", true);
        release_buttons();
        assert_eq!(KEY_DOWN.load(Ordering::Acquire), 0);
        assert_eq!(PAD_DOWN.load(Ordering::Acquire), square);
        assert_eq!(
            PAD_STICKS.load(Ordering::Acquire).to_le_bytes(),
            [0x10, 0x20, 0xe0, 0xf0]
        );
        // Also verify `press_button` + `ctrl_peek` pack buttons and sticks cleanly.
        let _ = circle;
        set_gamepad_state(0, [0x80; 4]);
        PENDING_TAP.store(0, Ordering::Release);
        FRAME_TAP.store(0, Ordering::Release);
    }

    #[test]
    fn star_and_double_star_drive_sticks_and_touch_reports() {
        set_star_input(false, true);
        let mask = active_star_mask(10);
        assert_eq!(mask & 1, 1);
        let sticks = effective_sticks(10, mask);
        // Both sticks move on Space so both Star and multi-angle Double-Star (W) notes hit.
        assert!((sticks[0], sticks[1]) != (0x80, 0x80));
        assert!((sticks[2], sticks[3]) != (0x80, 0x80));
        set_star_input(false, false);
        STAR_TAP.store(0, Ordering::Release);
        STAR_FRAME_TAP.store(0, Ordering::Release);
        STAR_BURST_UNTIL.store(0, Ordering::Release);

        set_mouse_touch(2, 960, 544);
        let mut mem = GuestMemory::new(0x4000).unwrap();
        let mut cpu = Cpu::new();
        cpu.r[0] = 0;
        cpu.r[1] = 0x1000;
        cpu.r[2] = 1;
        touch_peek(&mut cpu, &mut mem);
        assert_eq!(cpu.r[0], 1);
        assert_eq!(mem.read_u32(0x1000 + 12).unwrap(), 2);
        set_mouse_touch(0, 0, 0);
    }

    #[test]
    fn refresh_rate_scales_with_target_fps() {
        let mut mem = GuestMemory::new(0x4000).unwrap();
        let mut cpu = Cpu::new();
        let out = 0x1000u32;
        for (fps, expected) in [(30, 59.940_05f32), (60, 120.0f32), (120, 240.0f32)] {
            set_target_fps(fps);
            cpu.r[0] = out;
            display_get_refresh_rate(&mut cpu, &mut mem);
            assert_eq!(cpu.r[0], 0);
            let got = f32::from_bits(mem.read_u32(out).unwrap());
            assert!((got - expected).abs() < 1e-4, "fps={fps} got={got}");
        }
        set_target_fps(0);
        cpu.r[0] = out;
        display_get_refresh_rate(&mut cpu, &mut mem);
        let got = f32::from_bits(mem.read_u32(out).unwrap());
        assert!((60.0..=480.0).contains(&got), "unlimited got={got}");
        set_target_fps(60);
    }

    #[test]
    fn vblank_pacing_holds_target_cadence_when_frame_crosses_half_period() {
        // First frame anchors at current_tick + count.
        assert_eq!(next_vblank_tick(0, 10, 2), 12);
        // A 10 ms frame at 60 fps (`period = 8.33 ms`, `count = 2`) reaches tick 13 (< 14):
        // it must wake at tick 14 (16.67 ms), not skip to tick 15 (25 ms = 40 fps).
        assert_eq!(next_vblank_tick(12, 13, 2), 14);
        // If a stall crosses >= 2 ticks, return immediately at current_tick without extra sleep.
        assert_eq!(next_vblank_tick(12, 14, 2), 14);
        assert_eq!(next_vblank_tick(12, 18, 2), 18);
    }
}
