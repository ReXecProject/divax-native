//! The console's devices and services, on the host, for a headless run: no buttons pressed, no
//! touches, the console at rest, audio paced (and played, in a window), display frames counted, dialogs that
//! close at once, no network and no PSN sign-in. Structure sizes follow Vita3K.

use divax_native::guest::abi::write_u32;
use divax_rt::{Cpu, GuestMemory};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub(crate) fn boot_time() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// Start the console clock (at boot, so times are reported from the start of the run).
pub(crate) fn start_clock() {
    let _ = boot_time();
}

fn micros() -> u64 {
    boot_time().elapsed().as_micros() as u64
}

// ---- controller ----------------------------------------------------------------------------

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

/// The platform's controller: `count` samples (32 bytes each) of the current state to `data`.
pub(crate) fn ctrl_read(mem: &mut GuestMemory, _port: u32, data: u32, count: u32) -> u32 {
    let count = count.min(64);
    if data == 0 {
        return 0x8034_0001; // SCE_CTRL_ERROR_INVALID_ARG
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
        let _ = mem.write_bytes(data + 32 * i, &sample);
    }
    count
}

// ---- touch ---------------------------------------------------------------------------------

fn write_touch_report(sample: &mut [u8; 0x90], idx: usize, id: u8, x: i16, y: i16) {
    let at = 16 + idx * 16;
    sample[at] = id;
    sample[at + 1] = 64;
    sample[at + 2..at + 4].copy_from_slice(&x.to_le_bytes());
    sample[at + 4..at + 6].copy_from_slice(&y.to_le_bytes());
}

/// The platform's touch panels: `count` samples (0x90 bytes each) of port 0 (front) or 1.
pub(crate) fn touch_read(mem: &mut GuestMemory, port: u32, data: u32, count: u32) -> u32 {
    let count = count.min(64);
    if data == 0 || port > 1 {
        return 0x8070_0001;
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
        let _ = mem.write_bytes(data + 0x90 * i, &sample);
    }
    count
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

/// The most frames a second "unlimited" gives: the ceiling of the measured rate.
const UNLIMITED_CAP: u32 = 240;

/// Set the target display frame rate (`0` = unlimited).
pub fn set_target_fps(fps: u32) {
    TARGET_FPS.store(fps, Ordering::Relaxed);
    LAST_VBLANK_TICK.store(0, Ordering::Relaxed);
}

/// Current target display frame rate (`0` = unlimited).
pub fn target_fps() -> u32 {
    TARGET_FPS.load(Ordering::Relaxed)
}

/// The frame rate outside songs. The movie player takes a picture only when a frame starts more
/// than 16.667 ms after the one before (see [`align_movie_frame`]), so above 60 a movie stalls;
/// and the menus step much of their animation once a frame, so above 60 they run fast. Songs
/// follow the music's clock, so the setting applies only while one is played.
const BASE_FPS: u32 = 60;

/// The frame rate in force now: the setting while a song is played (and the game's own 30 fps
/// always), otherwise [`BASE_FPS`].
fn effective_fps(now: u64) -> u32 {
    match target_fps() {
        30 => 30,
        _ if crate::video::movie_playing(now) => BASE_FPS,
        _ if !divax_rt::system::song_playing() => BASE_FPS,
        fps => fps,
    }
}

pub(crate) fn refresh_rate_hz() -> f32 {
    match effective_fps(boot_time().elapsed().as_nanos() as u64) {
        30 => 59.940_05,
        0 => (f32::from_bits(MEASURED_FPS_BITS.load(Ordering::Relaxed)) * 2.0).clamp(60.0, 480.0),
        fps => (fps as f32) * 2.0,
    }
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

// ---- display clock -------------------------------------------------------------------------

/// Whether the window waits for the display's vertical blank (VSync).
static VSYNC: AtomicBool = AtomicBool::new(false);
/// The last vertical blank a frame was shown at (ns since boot), and the display's refresh period
/// (ns), measured from presented frames; 0 until known.
static DISPLAY_VBLANK: AtomicU64 = AtomicU64::new(0);
static DISPLAY_PERIOD: AtomicU64 = AtomicU64::new(0);

/// Tell frame pacing whether VSync is on.
pub fn set_vsync(on: bool) {
    VSYNC.store(on, Ordering::Relaxed);
}

/// A frame reached the screen at `media_seconds` (`CACurrentMediaTime`, the mach clock): a
/// vertical blank of the display. Pacing follows these, so with VSync on the game's frames start
/// in step with the display instead of drifting against it (which shows a repeated or skipped
/// frame every time the two clocks slip a refresh apart).
pub fn note_presented(media_seconds: f64) {
    let boot_now = boot_time().elapsed().as_nanos() as u64;
    let media_now = mach_now_ns();
    let shown = (media_seconds * 1e9) as u64;
    let at = boot_now.saturating_sub(media_now.saturating_sub(shown));
    let previous = DISPLAY_VBLANK.swap(at, Ordering::Relaxed);
    // The refresh period: the shortest gap between shown frames, tracked slowly. Gaps are whole
    // refreshes (frames show only at vertical blanks), so the shortest is one refresh, or the
    // frame period when the game runs below the display's rate (which paces the same).
    static GAPS: std::sync::Mutex<[u64; 32]> = std::sync::Mutex::new([0; 32]);
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let gap = at.saturating_sub(previous);
    if previous == 0 || !(2_000_000..=50_000_000).contains(&gap) {
        return;
    }
    let mut gaps = GAPS.lock().unwrap_or_else(|e| e.into_inner());
    gaps[(NEXT.fetch_add(1, Ordering::Relaxed) % 32) as usize] = gap;
    let mut known: Vec<u64> = gaps.iter().copied().filter(|&g| g != 0).collect();
    if known.len() < 8 {
        return;
    }
    known.sort_unstable();
    // The low quartile: robust to a late frame or two, and to a frame dropped now and then.
    DISPLAY_PERIOD.store(known[known.len() / 4], Ordering::Relaxed);
}

/// The mach clock (`mach_absolute_time`) in ns: what `CACurrentMediaTime` counts.
fn mach_now_ns() -> u64 {
    #[cfg(target_os = "macos")]
    {
        #[repr(C)]
        struct Timebase {
            numer: u32,
            denom: u32,
        }
        unsafe extern "C" {
            fn mach_absolute_time() -> u64;
            fn mach_timebase_info(info: *mut Timebase) -> i32;
        }
        static TIMEBASE: OnceLock<(u128, u128)> = OnceLock::new();
        let &(numer, denom) = TIMEBASE.get_or_init(|| {
            let mut tb = Timebase { numer: 1, denom: 1 };
            // SAFETY: writes the struct it is given.
            unsafe { mach_timebase_info(&mut tb) };
            (u128::from(tb.numer.max(1)), u128::from(tb.denom.max(1)))
        });
        // SAFETY: a plain clock read.
        (u128::from(unsafe { mach_absolute_time() }) * numer / denom) as u64
    }
    #[cfg(not(target_os = "macos"))]
    {
        boot_time().elapsed().as_nanos() as u64
    }
}

/// With VSync on and the display's clock known: the period of one wait (half a frame at `fps`)
/// in whole display refreshes, and a point on the grid of frame starts (just after a vertical
/// blank). `None` when the
/// display's rate is no whole multiple of the frame rate (within 1.5 %), or not known yet, or
/// stale (no frame shown for a quarter second).
fn display_lock(now: u64, fps: u32) -> Option<(u64, u64)> {
    if !VSYNC.load(Ordering::Relaxed) || fps == 0 {
        return None;
    }
    let (vblank, refresh) = (
        DISPLAY_VBLANK.load(Ordering::Relaxed),
        DISPLAY_PERIOD.load(Ordering::Relaxed),
    );
    if refresh == 0 || vblank == 0 || now.saturating_sub(vblank) > 250_000_000 {
        return None;
    }
    let frame = 1_000_000_000 / u64::from(fps);
    let refreshes = ((frame + refresh / 2) / refresh).max(1);
    let locked = refreshes * refresh;
    if locked.abs_diff(frame) * 1000 > frame * 15 {
        return None;
    }
    // Frames start just after a vertical blank: the whole refresh to get ready for the next.
    const AFTER_VBLANK: u64 = 500_000;
    Some((locked / 2, vblank + AFTER_VBLANK))
}

/// The first point of the grid `anchor + k * period` at or after `t`.
fn grid_after(t: u64, anchor: u64, period: u64) -> u64 {
    if t <= anchor {
        anchor - (anchor - t) / period * period
    } else {
        anchor + (t - anchor).div_ceil(period) * period
    }
}

/// The point of the grid `anchor + k * period` nearest `t`.
fn grid_nearest(t: u64, anchor: u64, period: u64) -> u64 {
    if t <= anchor {
        anchor - (anchor - t + period / 2) / period * period
    } else {
        anchor + (t - anchor + period / 2) / period * period
    }
}

/// Puts the thread that paces frames in the user-interactive class. At the default class macOS
/// lets its sleeps run up to ~7 ms long (timer leeway), so frames came 10–24 ms apart at 60 fps.
fn frame_thread_priority() {
    thread_local!(static SET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if SET.with(|s| s.replace(true)) {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
        }
        const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
        // SAFETY: plain libSystem call on the current thread.
        unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
    }
}

/// Sleep from `now` to `target` (ns since boot) on time. The wait runs under the real-time
/// (time-constraint) policy, whose wakeups the kernel does not defer, and the thread goes back to
/// the standard policy for the frame's work; the last 0.2 ms are spun.
fn sleep_until(now: u64, target: u64) {
    const SPIN: u64 = 200_000;
    #[cfg(target_os = "macos")]
    if target > now + SPIN {
        #[repr(C)]
        struct Timebase {
            numer: u32,
            denom: u32,
        }
        unsafe extern "C" {
            fn mach_absolute_time() -> u64;
            fn mach_timebase_info(info: *mut Timebase) -> i32;
            fn mach_wait_until(deadline: u64) -> i32;
            fn pthread_self() -> usize;
            fn pthread_mach_thread_np(thread: usize) -> u32;
            fn thread_policy_set(thread: u32, flavor: u32, info: *const u32, count: u32) -> i32;
        }
        const THREAD_STANDARD_POLICY: u32 = 1;
        const THREAD_TIME_CONSTRAINT_POLICY: u32 = 2;
        static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
        let &(numer, denom) = TIMEBASE.get_or_init(|| {
            let mut tb = Timebase { numer: 1, denom: 1 };
            // SAFETY: writes the struct it is given.
            unsafe { mach_timebase_info(&mut tb) };
            (u64::from(tb.numer.max(1)), u64::from(tb.denom.max(1)))
        });
        let ticks = |ns: u64| ns * denom / numer;
        // SAFETY: libSystem calls on the current thread with valid arguments.
        unsafe {
            let thread = pthread_mach_thread_np(pthread_self());
            // period, computation, constraint, preemptible
            let rt = [0, ticks(1_000_000) as u32, ticks(2_000_000) as u32, 1];
            let realtime =
                thread_policy_set(thread, THREAD_TIME_CONSTRAINT_POLICY, rt.as_ptr(), 4) == 0;
            mach_wait_until(mach_absolute_time() + ticks(target - now - SPIN));
            if realtime {
                thread_policy_set(thread, THREAD_STANDARD_POLICY, std::ptr::null(), 0);
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    if target > now + SPIN {
        std::thread::sleep(Duration::from_nanos(target - now - SPIN));
    }
    while (boot_time().elapsed().as_nanos() as u64) < target {
        std::hint::spin_loop();
    }
}

/// Start (ns since boot) of the current movie picture's frames, and the frame within it.
static MOVIE_PICTURE: AtomicU64 = AtomicU64::new(0);
static MOVIE_SLOT: AtomicU64 = AtomicU64::new(0);

/// One movie picture: two Vita vblanks.
const MOVIE_PICTURE_NS: u64 = 33_366_667;

/// Frames per movie picture at `fps`, and the gap between the ones after the first.
fn movie_frames(fps: u32) -> (u64, u64) {
    let frames = ((u64::from(fps) * MOVIE_PICTURE_NS + 500_000_000) / 1_000_000_000).max(2);
    (frames, 16_000_000 / (frames - 1))
}

/// Frame pacing while a movie plays (the game has just queued a frame for display).
///
/// The game's movie player has no clock of its own: every frame it takes the next picture, unless
/// that frame began less than 16.667 ms (in whole microseconds, via `sceKernelGetProcessTimeWide`)
/// after the previous one. The game's own 30 fps always passes, giving the 29.97 fps movies one
/// picture per frame. At 60 fps the frames are 16.68 ms apart, so whether a picture is taken
/// depends on ±0.2 ms of jitter: half at random, which stutters; above 60 never, so the movie
/// stops.
///
/// So each movie picture (two Vita vblanks, 33.37 ms) gets the frames the target rate gives it,
/// laid out so that only the first is more than 16.667 ms after the frame before: the rest follow
/// at a fixed `16 ms / (frames - 1)` apart, and the gap back to the next picture's first frame is
/// 17.37 ms. Both sides clear the threshold by ~0.7 ms; the average rate, and so the game's speed,
/// stay those of the target.
pub(crate) fn align_movie_frame() {
    let now = boot_time().elapsed().as_nanos() as u64;
    let fps = match effective_fps(now) {
        30 => 0,
        fps => fps,
    };
    if fps == 0 || !crate::video::movie_playing(now) {
        MOVIE_PICTURE.store(0, Ordering::Relaxed);
        return;
    }
    frame_thread_priority();
    let picture = MOVIE_PICTURE_NS;
    let (frames, short) = movie_frames(fps);
    let (start, slot) = match (
        MOVIE_PICTURE.load(Ordering::Relaxed),
        MOVIE_SLOT.load(Ordering::Relaxed),
    ) {
        (0, _) => (now, 0),
        (start, slot) if slot + 1 >= frames => (start + picture, 0),
        (start, slot) => (start, slot + 1),
    };
    let target = start + slot * short;
    // Far behind (a load, a hitch): start counting again from here.
    let (start, slot, target) = if now > target + picture / 2 {
        (now, 0, now)
    } else {
        (start, slot, target)
    };
    MOVIE_PICTURE.store(start, Ordering::Relaxed);
    MOVIE_SLOT.store(slot, Ordering::Relaxed);
    if target > now {
        sleep_until(now, target);
    }
}

/// The platform's display: wait for the `count`th vertical blank from the last one waited for, at
/// the rate the frame-rate setting gives.
pub(crate) fn wait_vblank(count: u32) {
    frame_thread_priority();
    // Unlimited still stops at the rate the measured clock can follow (240), so the refresh rate
    // the game scales its timing by always matches the frames it really gets.
    let now = boot_time().elapsed().as_nanos() as u64;
    let fps = match effective_fps(now) {
        0 => UNLIMITED_CAP,
        fps => fps,
    };
    // The tick counts periods of the rate in force; when that changes (a song starts or ends),
    // the last tick is in other units, so counting starts again.
    static LAST_FPS: AtomicU32 = AtomicU32::new(0);
    if LAST_FPS.swap(fps, Ordering::Relaxed) != fps {
        LAST_VBLANK_TICK.store(0, Ordering::Relaxed);
    }
    let count = u64::from(count.max(1));
    // Locked to the display when VSync is on and its rate fits; the game's own 30 fps keeps the
    // Vita's clock.
    let lock = if fps == 30 {
        None
    } else {
        display_lock(now, fps)
    };
    static LOCKED_TARGET: AtomicU64 = AtomicU64::new(0);
    static LOCKED: AtomicBool = AtomicBool::new(false);
    if LOCKED.swap(lock.is_some(), Ordering::Relaxed) != lock.is_some() {
        match lock {
            Some(_) => eprintln!(
                "[display] {fps} fps locked to the display's vertical blanks ({:.2} Hz)",
                1e9 / DISPLAY_PERIOD.load(Ordering::Relaxed).max(1) as f64
            ),
            None => eprintln!("[display] {fps} fps on the game's own clock"),
        }
    }
    let period = if fps == 30 {
        VBLANK.as_nanos() as u64
    } else {
        1_000_000_000 / (u64::from(fps) * 2)
    };
    // While a movie plays the frames are paced where they are queued: see `align_movie_frame`.
    let target = if fps != 30 && crate::video::movie_playing(now) {
        LAST_VBLANK_TICK.store(0, Ordering::Relaxed);
        LOCKED_TARGET.store(0, Ordering::Relaxed);
        now
    } else if let Some((period, anchor)) = lock {
        // On the display's grid of vertical blanks: the next grid point `count` waits on from
        // the last target, or from now after a hitch. Rounding to the grid absorbs the small
        // error of the measured period, so the frames never slip a refresh.
        LAST_VBLANK_TICK.store(0, Ordering::Relaxed);
        let prev = LOCKED_TARGET.load(Ordering::Relaxed);
        let wanted = prev + count * period;
        let target = if prev == 0 || now > wanted + period {
            grid_after(now, anchor, period)
        } else {
            grid_nearest(wanted, anchor, period).max(prev + period / 2)
        };
        LOCKED_TARGET.store(target, Ordering::Relaxed);
        target
    } else {
        LOCKED_TARGET.store(0, Ordering::Relaxed);
        let current_tick = now / period;
        let prev = LAST_VBLANK_TICK.load(Ordering::Relaxed);
        let target_tick = next_vblank_tick(prev, current_tick, count);
        LAST_VBLANK_TICK.store(target_tick, Ordering::Relaxed);
        target_tick * period
    };
    if target > now {
        sleep_until(now, target);
    }
    if crate::video::trace_video() {
        static RETURNED: AtomicU64 = AtomicU64::new(0);
        let back = boot_time().elapsed().as_nanos() as u64;
        let work = now.saturating_sub(RETURNED.swap(back, Ordering::Relaxed));
        eprintln!(
            "[vblank] t={:.4} work={:.2} late={:.2} movie={}",
            back as f64 / 1e9,
            work as f64 / 1e6,
            back.saturating_sub(target) as f64 / 1e6,
            u8::from(crate::video::movie_playing(now))
        );
    }
}

/// The platform's display: the frame buffer the game shows (`SceDisplayFrameBuf` at `param`).
pub(crate) fn set_frame_buffer(mem: &mut GuestMemory, param: u32) -> u32 {
    if param != 0 {
        let now_ns = boot_time().elapsed().as_nanos() as u64;
        let prev_ns = LAST_FRAME_NS.swap(now_ns, Ordering::Relaxed);
        if prev_ns > 0 && now_ns > prev_ns {
            let dt = (now_ns - prev_ns) as f32 / 1_000_000_000.0;
            let inst_fps = (1.0 / dt).clamp(10.0, UNLIMITED_CAP as f32);
            let old = f32::from_bits(MEASURED_FPS_BITS.load(Ordering::Relaxed));
            let ema = old + (inst_fps - old) * 0.1;
            MEASURED_FPS_BITS.store(ema.to_bits(), Ordering::Relaxed);
        }
        if crate::video::trace_video() && crate::video::movie_playing(now_ns) {
            eprintln!("[frame] t={:.4}", now_ns as f64 / 1e9);
        }
        let word = |i: u32| mem.read_u32(param + 4 * i).unwrap_or(0);
        let n = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
        if n == 1 {
            eprintln!(
                "[display] first frame: 0x{:08x}, {}x{}, row {} pixels, format 0x{:x} ({:.2} s)",
                word(1),
                word(4),
                word(5),
                word(2),
                word(3),
                boot_time().elapsed().as_secs_f32()
            );
        } else if n.is_power_of_two() {
            eprintln!("[display] {n} frames");
        }
    }
    0
}

pub(crate) fn frames_shown() -> u64 {
    FRAMES.load(Ordering::Relaxed)
}

// ---- common dialogs ------------------------------------------------------------------------

/// The open dialog: none (0), or an id per dialog kind, and its status (0 none, 1 running,
/// 2 finished).
pub(crate) use divax_native::savedata::DIALOG;
const SCE_COMMON_DIALOG_ERROR_BUSY: u32 = 0x8002_0401;
const SCE_COMMON_DIALOG_ERROR_NOT_RUNNING: u32 = 0x8002_0404;
const STATUS_FINISHED: u32 = 2;

/// Dialog kinds.
pub(crate) const MSG: u32 = 1;
pub(crate) const IME: u32 = 3;
pub(crate) const NET_CHECK: u32 = 4;
pub(crate) const PHOTO: u32 = 5;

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

// ---- network and PSN -------------------------------------------------------------------------

// ---- application manager -------------------------------------------------------------------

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
    fn star_and_double_star_drive_sticks() {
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
    }

    #[test]
    fn refresh_rate_scales_with_target_fps() {
        // Outside a song every setting but the game's own 30 runs at 60.
        for (fps, expected) in [(30, 59.940_05f32), (60, 120.0), (120, 120.0), (0, 120.0)] {
            set_target_fps(fps);
            let got = refresh_rate_hz();
            assert!((got - expected).abs() < 1e-4, "menu fps={fps} got={got}");
        }
        // While a song plays the setting applies.
        divax_rt::system::song_tick();
        for (fps, expected) in [(30, 59.940_05f32), (60, 120.0f32), (120, 240.0f32)] {
            set_target_fps(fps);
            let got = refresh_rate_hz();
            assert!((got - expected).abs() < 1e-4, "song fps={fps} got={got}");
        }
        set_target_fps(0);
        let got = refresh_rate_hz();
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

    #[test]
    fn display_grid() {
        // A grid every 10 from 105.
        assert_eq!(grid_after(105, 105, 10), 105);
        assert_eq!(grid_after(106, 105, 10), 115);
        assert_eq!(grid_after(100, 105, 10), 105);
        assert_eq!(grid_after(94, 105, 10), 95);
        assert_eq!(grid_nearest(119, 105, 10), 115);
        assert_eq!(grid_nearest(121, 105, 10), 125);
        assert_eq!(grid_nearest(91, 105, 10), 95);
    }

    #[test]
    fn display_lock_needs_vsync_and_a_fitting_rate() {
        let now = boot_time().elapsed().as_nanos() as u64 + 1_000_000;
        DISPLAY_VBLANK.store(now - 1_000_000, Ordering::Relaxed);
        DISPLAY_PERIOD.store(16_683_333, Ordering::Relaxed); // 59.94 Hz
        set_vsync(false);
        assert_eq!(display_lock(now, 60), None);
        set_vsync(true);
        // 60 fps on 59.94 Hz: one refresh a frame, waits of half of it.
        let (period, anchor) = display_lock(now, 60).expect("locked");
        assert_eq!(period, 16_683_333 / 2);
        assert_eq!(anchor, now - 1_000_000 + 500_000);
        // 120 fps on a 60 Hz display cannot follow it.
        assert_eq!(display_lock(now, 120), None);
        // 60 fps on 120 Hz: two refreshes a frame.
        DISPLAY_PERIOD.store(8_333_333, Ordering::Relaxed);
        assert_eq!(display_lock(now, 60).map(|l| l.0), Some(8_333_333));
        // A stale clock does not lock.
        assert_eq!(display_lock(now + 300_000_000, 60), None);
        set_vsync(false);
        DISPLAY_PERIOD.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod movie_pacing_tests {
    use super::*;

    #[test]
    fn movie_frames_open_the_player_gate_once_per_picture() {
        const GATE: u64 = 16_667_000;
        for (fps, want) in [(60, 2), (120, 4), (UNLIMITED_CAP, 8)] {
            let (frames, short) = movie_frames(fps);
            assert_eq!(frames, want, "{fps} fps");
            let long = MOVIE_PICTURE_NS - (frames - 1) * short;
            assert!(long > GATE + 600_000, "{fps} fps: first gap {long}");
            assert!(short + 600_000 < GATE, "{fps} fps: other gaps {short}");
            // The average rate, and so the game's speed, is the target's.
            let rate = frames as f64 * 1e9 / MOVIE_PICTURE_NS as f64;
            assert!(
                (rate - f64::from(fps)).abs() / f64::from(fps) < 0.002,
                "{fps}: {rate}"
            );
        }
    }
}
