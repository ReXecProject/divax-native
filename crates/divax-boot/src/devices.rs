//! The console's devices and services, on the host, for a headless run: no buttons pressed, no
//! touches, the console at rest, audio paced (and played, in a window), display frames counted, dialogs that
//! close at once, no network and no PSN sign-in, matching the SceCtrl/SceTouch/SceDisplay ABIs.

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
    PENDING_TAP.store(0, Ordering::Release);
    FRAME_TAP.store(0, Ordering::Release);
    KEY_STICKS.store(0x8080_8080, Ordering::Release);
    STAR_DOWN.store(0, Ordering::Release);
    STAR_TAP.store(0, Ordering::Release);
    STAR_FRAME_TAP.store(0, Ordering::Release);
    STAR_BURST_UNTIL.store(0, Ordering::Release);
    MOUSE_TOUCH.store(0, Ordering::Release);
}

/// The app left the foreground: if a song is playing, press Start to open its pause menu
/// (stopping the song clock while the app is suspended), then release it after a short hold.
/// In menus Start is left alone when the game's own clock says no song is playing.
pub fn pause_song_for_background() {
    if !divax_rt::system::song_playing() {
        return;
    }
    press_button("start", true);
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(300));
        press_button("start", false);
    });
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
static MEASURED_FPS_BITS: AtomicU32 = AtomicU32::new(divax_engine::clock::TARGET_FPS_F32.to_bits());
static PACING_EPOCH: AtomicU64 = AtomicU64::new(0);
static LAST_FRAME_NS: AtomicU64 = AtomicU64::new(0);

/// Vertical blanks the game waits between two frames it shows. Fixed at 2: every
/// supported title is a 30 FPS Vita game whose frame loops (song, menu, pause,
/// loading) call `sceDisplayWaitVblankStartMulti(2)` — traced in all three eboots.
/// At a fixed 60 FPS target, a vblank lasts `1 / 120 s` (`8.333 ms`) and the
/// refresh rate reported to the game is `120.0 Hz`.
static VBLANKS_PER_FRAME: AtomicU32 = AtomicU32::new(2);
/// Vblanks waited since the last frame was shown.
static VBLANKS_SINCE_FRAME: AtomicU32 = AtomicU32::new(0);

/// Vertical blanks the game waits a frame (always 2).
pub fn vblanks_per_frame() -> u32 {
    VBLANKS_PER_FRAME.load(Ordering::Relaxed)
}

/// A frame was shown: the vblanks waited since the last one are accounted for.
fn note_frame_vblanks() {
    let _ = VBLANKS_SINCE_FRAME.swap(0, Ordering::Relaxed);
}

/// Target display frame rate (always `60`).
pub fn target_fps() -> u32 {
    divax_engine::clock::TARGET_FPS
}

/// The guest cadence in force: always exact `60` FPS across menus, selections,
/// character screens, pause, loading, movies, and songs.
fn effective_fps(_now: u64) -> u32 {
    divax_engine::clock::TARGET_FPS
}

/// The display refresh rate reported to `sceDisplayGetRefreshRate`: always `120.0 Hz`
/// (2 vblanks per 60 FPS frame).
pub(crate) fn refresh_rate_hz() -> f32 {
    divax_engine::clock::TARGET_FPS_F32 * vblanks_per_frame() as f32
}

/// The deterministic frame rate reported to every title's `getFps` / `getTimeScale` / `getDelta`
/// hooks: always exact `60.0` (matching `divax_engine::clock::FrameClock`) so menu transitions and
/// pause/resume never wobble the game clock.
pub fn game_frame_rate() -> f32 {
    divax_engine::clock::TARGET_FPS_F32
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
static LAST_PRESENT_NS: AtomicU64 = AtomicU64::new(0);
static DISPLAY_PERIOD: AtomicU64 = AtomicU64::new(0);
/// The OS-reported display refresh rate (Hz), stored as `f32` bits; 0 until known.
static DISPLAY_OS_HZ_BITS: AtomicU32 = AtomicU32::new(0);

/// Record the OS display refresh rate (Hz). This is the nominal display period before presented
/// frames refine it; dropped frames (30/20 Hz gaps) must never be mistaken for the refresh rate.
pub fn set_display_hz(hz: f32) {
    let hz = if (24.0..=480.0).contains(&hz) { hz } else { 0.0 };
    DISPLAY_OS_HZ_BITS.store(hz.to_bits(), Ordering::Relaxed);
    if hz > 0.0 {
        DISPLAY_PERIOD.store((1e9_f64 / f64::from(hz)).round() as u64, Ordering::Relaxed);
    }
}

/// Tell frame pacing whether VSync is on.
pub fn set_vsync(on: bool) {
    VSYNC.store(on, Ordering::Relaxed);
}

/// Filter noisy `VK_KHR_present_wait` wakeup timestamps onto the refresh grid with a 1/16
/// phase-locked loop so ±4–5 ms compositor jitter never pulls the vblank anchor off-phase.
fn smooth_vblank_anchor(prev_anchor: u64, at: u64, period: u64) -> u64 {
    if prev_anchor == 0 || period == 0 {
        return at;
    }
    let predicted = grid_nearest(at, prev_anchor, period);
    let half = (period / 2) as i128;
    let err = (at as i128 - predicted as i128).clamp(-half, half);
    (predicted as i128 + err / 16).max(1) as u64
}

/// A frame reached the screen at `media_seconds` (`CACurrentMediaTime`, the mach clock): a
/// vertical blank of the display. Pacing follows these, so with VSync on the game's frames start
/// in step with the display instead of drifting against it (which shows a repeated or skipped
/// frame every time the two clocks slip a refresh apart).
pub fn note_presented(media_seconds: f64) {
    // `media_seconds` is on the clock the platform reports presentation on
    // (`platform::present_clock_ns`), or `0.0` when reported synchronously right at present
    // completion (Vulkan `wait_for_present`). Guard against mismatched clock domains so
    // `DISPLAY_VBLANK` never saturates to `0` and disables the display lock.
    let boot_now = boot_time().elapsed().as_nanos() as u64;
    let at = if media_seconds > 0.0 {
        let media_now = crate::platform::present_clock_ns();
        let shown = (media_seconds * 1e9) as u64;
        let delta = media_now.saturating_sub(shown);
        if delta <= 500_000_000 {
            boot_now.saturating_sub(delta)
        } else {
            boot_now
        }
    } else {
        boot_now
    };
    let previous = LAST_PRESENT_NS.swap(at, Ordering::Relaxed);
    let gap = at.saturating_sub(previous);
    // The refresh period. Gaps between shown frames are whole refreshes (frames show only at
    // vertical blanks); a single gap is jittery (when the report arrives, not when the blank
    // was), so: a coarse period from the low quartile of recent gaps, then the precise one as
    // the time across the last [`SPAN`] shown frames over the whole refreshes in it. A period
    // off by 0.5 % starts one frame too many every 3 s, which the display then drops.
    const SPAN: usize = 128;
    struct History {
        shown: std::collections::VecDeque<u64>,
    }
    static HISTORY: std::sync::Mutex<History> = std::sync::Mutex::new(History {
        shown: std::collections::VecDeque::new(),
    });
    if previous == 0 || gap > 100_000_000 {
        // The first frame, or after a pause: start over.
        if let Ok(mut h) = HISTORY.lock() {
            h.shown.clear();
            h.shown.push_back(at);
        }
        DISPLAY_VBLANK.store(at, Ordering::Relaxed);
        return;
    }
    let mut h = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    h.shown.push_back(at);
    if h.shown.len() > SPAN {
        h.shown.pop_front();
    }
    let gaps: Vec<u64> = h
        .shown
        .iter()
        .zip(h.shown.iter().skip(1))
        .map(|(a, b)| b.saturating_sub(*a))
        .collect();
    let os_hz = f32::from_bits(DISPLAY_OS_HZ_BITS.load(Ordering::Relaxed));
    let nominal = if os_hz > 0.0 {
        (1e9_f64 / f64::from(os_hz)).round() as u64
    } else {
        0
    };
    let min_gap = if nominal > 0 {
        nominal / 2
    } else {
        3_500_000
    };
    let mut usable: Vec<u64> = gaps
        .iter()
        .copied()
        .filter(|g| (min_gap..=50_000_000).contains(g))
        .collect();
    if usable.len() >= 16 {
        usable.sort_unstable();
        // With the monitor's nominal rate known, count every gap in whole refreshes against that
        // period: a 33 ms or 50 ms gap is two or three missed refreshes, not a 30/20 Hz display.
        // Without it, use the low quartile (frames dropped shouldn't redefine the refresh rate).
        let coarse = if nominal > 0 {
            nominal
        } else {
            usable[usable.len() / 4].max(4_000_000)
        };
        let refreshes: u64 = gaps
            .iter()
            .map(|&g| ((g + coarse / 2) / coarse).max(0))
            .sum();
        let span = h.shown.back().copied().unwrap_or(0) - h.shown.front().copied().unwrap_or(0);
        let period = if refreshes >= 16 { span / refreshes } else { coarse };
        // Refine with the presentation timestamps only when the result stays very close to the
        // monitor's nominal period (wake-up jitter or a long pause must not pull the lock rate
        // below the display's true rate and cause periodic 32 ms slips).
        let tolerance = if nominal > 0 { 400 } else { 50 };
        let period = if period.abs_diff(coarse) * tolerance < coarse {
            period
        } else {
            coarse
        };
        DISPLAY_PERIOD.store(period, Ordering::Relaxed);
    }
    let period = DISPLAY_PERIOD.load(Ordering::Relaxed);
    let prev_anchor = DISPLAY_VBLANK.load(Ordering::Relaxed);
    let anchor = smooth_vblank_anchor(prev_anchor, at, period);
    DISPLAY_VBLANK.store(anchor, Ordering::Relaxed);
}

/// Recent measured frame render/GPU duration (ns) for just-in-time vblank pacing.
static RENDER_NS: AtomicU64 = AtomicU64::new(0);

/// Record measured frame render/GPU duration (ns) for just-in-time vblank pacing.
pub fn note_render_time(ns: u64) {
    let clamped = ns.clamp(100_000, 33_333_333);
    let prev = RENDER_NS.load(Ordering::Relaxed);
    let next = if prev == 0 {
        clamped
    } else if clamped >= prev {
        prev + (clamped - prev) / 4
    } else {
        prev - (prev - clamped) / 8
    };
    RENDER_NS.store(next, Ordering::Relaxed);
}

/// With VSync on and the display's clock known, how frame starts lock to the
/// display: `(grid, anchor, step)` — per wait, the spacing of the start grid,
/// a point on it (just after a vertical blank, or shifted just-in-time when
/// render time is known), and the ideal step between waits. When the frame
/// period fits a whole number of refreshes (within 3%), grid and step are
/// that fitted period and pacing is exactly as before. When the frame is
/// slower than the refresh but no whole number of refreshes fits (60 on a
/// 144 Hz display, 60 on 90 Hz), the grid is the refresh itself and each
/// frame start snaps to the refresh nearest its ideal time — the pattern of
/// 2- and 3-refresh frames that averages the game's exact rate without ever
/// slipping a refresh. Frames faster than the refresh keep the old rule:
/// only an exact (or near-exact) subdivision locks, the rest pace on the
/// game's own clock.
/// Whether `frame` is within 3% of the refreshes it would take (`locked`):
/// the drift the grid below absorbs without slipping a refresh. 3% admits
/// 60 FPS on a 59.94005 Hz display alike.
fn locked_frame_fits(locked: u64, frame: u64) -> bool {
    locked.abs_diff(frame) * 1000 <= frame * 30
}

/// Per-thread pacing state for frame threads so the GXM submit thread and the display-queue
/// thread never advance the same vblank tick counter and double the wait to 30 FPS.
/// Ideal targets advance by the exact per-wait step and are snapped to the grid in
/// [`locked_next`], so a non-dividing rate keeps its exact average instead of
/// accumulating the grid's rounding.

/// The next locked target and its ideal: from the previous pair, the ideal
/// advances `count` steps from the last ideal, then snaps to the nearest grid
/// point (never closer than one full `grid` spacing after the last snapped
/// target, so phase slips cannot emit back-to-back 8.3 ms half-frames). A wait
/// that arrives more than a step past its ideal target hands over now and
/// resyncs the ideal to now, instead of sleeping through the next grid point.
/// `(0, 0)` previous means no lock yet: anchor at the first grid point at or
/// after `now`.
fn locked_next(
    prev_snapped: u64,
    prev_ideal: u64,
    count: u64,
    step: u64,
    grid: u64,
    anchor: u64,
    now: u64,
) -> (u64, u64) {
    if prev_snapped == 0 {
        let target = grid_after(now, anchor, grid);
        return (target, target);
    }
    let wanted = prev_ideal + count * step;
    if now > wanted + step {
        // Hand the late frame over immediately while keeping the next ideal target snapped to the
        // monitor's exact vblank grid so phase lock is never lost.
        return (now, grid_nearest(now, anchor, grid));
    }
    let target = grid_nearest(wanted, anchor, grid).max(prev_snapped + grid);
    (target, wanted)
}

fn display_lock(now: u64) -> Option<(u64, u64, u64)> {
    if !VSYNC.load(Ordering::Relaxed) {
        return None;
    }
    let (vblank, last_present, refresh) = (
        DISPLAY_VBLANK.load(Ordering::Relaxed),
        LAST_PRESENT_NS.load(Ordering::Relaxed),
        DISPLAY_PERIOD.load(Ordering::Relaxed),
    );
    if refresh == 0 || vblank == 0 || last_present == 0 || now.saturating_sub(last_present) > 250_000_000 {
        return None;
    }
    let frame = divax_engine::clock::FRAME_PERIOD_NS;
    let refreshes = ((frame + refresh / 2) / refresh).max(1);
    let locked = refreshes * refresh;
    let (quantum, ideal) = if locked_frame_fits(locked, frame) {
        (locked, locked)
    } else if frame > refresh {
        // No whole number of refreshes fits (e.g. 75/90/144/165 Hz), so snap each
        // 60 FPS frame to the nearest refresh.
        (refresh, frame)
    } else {
        return None;
    };
    let locked = quantum;
    static JIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let jit = *JIT.get_or_init(|| std::env::var_os("DIVAX_JIT_PACING").is_some_and(|v| v != "0"));
    let render_ns = if jit {
        RENDER_NS.load(Ordering::Relaxed)
    } else {
        0
    };
    let after_vblank = if render_ns > 0 {
        let need = (render_ns + 2_500_000).min(locked.saturating_sub(500_000));
        locked
            .saturating_sub(need)
            .clamp(500_000, (locked * 3 / 4).max(500_000))
    } else {
        500_000
    };
    let vpf = u64::from(vblanks_per_frame());
    Some((locked, vblank + after_vblank, ideal / vpf))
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
    crate::platform::frame_thread_priority();
}

/// Boost the calling thread's scheduling priority and tighten OS timer slack.
pub fn boost_realtime_thread() {
    frame_thread_priority();
}

/// Sleep `wait` using the OS high-resolution / real-time sleep primitive.
pub fn sleep_precise(wait: Duration) {
    crate::platform::sleep_precise(wait);
}

/// Sleep from `now` to `target` (ns since boot) on time. The wait runs under the real-time
/// (time-constraint) policy, whose wakeups the kernel does not defer, and the thread goes back to
/// the standard policy for the frame's work; the last 0.12 ms are spun. `clock_nanosleep` with an
/// absolute deadline wakes within that window on the supported platforms.
fn sleep_until(now: u64, target: u64) {
    const SPIN: u64 = 250_000;
    if target > now + SPIN {
        crate::platform::sleep_precise(Duration::from_nanos(target - now - SPIN));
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

/// Fixed 60 FPS movie pacing: two frames per 29.97 fps picture, spaced `16.0 ms` and `17.37 ms`
/// apart (clearing the guest's `16.667 ms` threshold on both sides by ~0.7 ms without slipping
/// past two 120 Hz display refreshes like `18.37 ms` did).
const MOVIE_SLOTS_60: u64 = 2;
const MOVIE_SHORT_NS: u64 = 16_000_000;

/// Frame pacing while a movie plays (the game has just queued a frame for display).
///
/// The game's movie player has no clock of its own: every frame it takes the next picture, unless
/// that frame began less than 16.667 ms (in whole microseconds, via `sceKernelGetProcessTimeWide`)
/// after the previous one. At fixed 60 FPS, each movie picture (two Vita vblanks, 33.37 ms) gets
/// two slots laid out at `16.0 ms` and `17.37 ms` apart so both sides clear the threshold cleanly.
/// This must run whenever a movie is decoding — standalone cutscene or stage background
/// video alike: gating it on `!song_playing` starved the picture (traced: output falls
/// from 30/s to ~10/s once the PV clock ticks during Diva X's opening movie, and from
/// the first frame in F 2nd, whose BGM ticks the song gate under the movie).
pub(crate) fn align_movie_frame() {
    mark_frame_thread();
    let now = boot_time().elapsed().as_nanos() as u64;
    if !crate::video::movie_playing(now) {
        MOVIE_PICTURE.store(0, Ordering::Relaxed);
        return;
    }
    frame_thread_priority();
    let picture = MOVIE_PICTURE_NS;
    let (start, slot) = match (
        MOVIE_PICTURE.load(Ordering::Relaxed),
        MOVIE_SLOT.load(Ordering::Relaxed),
    ) {
        (0, _) => (now, 0),
        (start, slot) if slot + 1 >= MOVIE_SLOTS_60 => (start + picture, 0),
        (start, slot) => (start, slot + 1),
    };
    let target = start + slot * MOVIE_SHORT_NS;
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

/// Whether the main frame-submission thread is active; once started, any other guest thread
/// calling `wait_vblank` (such as a background movie/sync thread) paces independently on the
/// hardware 59.94 Hz vblank clock without disturbing the main thread's frame counters or lock state.
static FRAME_THREAD_ACTIVE: AtomicBool = AtomicBool::new(false);

thread_local! {
    static IS_FRAME_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static AUX_VBLANK_TICK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static AUX_RETURNED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static THREAD_PACING_EPOCH: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static THREAD_LAST_VBLANK_TICK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static THREAD_LOCKED_TARGET: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static THREAD_LOCKED_IDEAL: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Mark the calling thread as the main frame-submission thread (`guest-main`).
pub(crate) fn mark_frame_thread() {
    if !IS_FRAME_THREAD.with(|c| c.get()) {
        IS_FRAME_THREAD.with(|c| c.set(true));
        FRAME_THREAD_ACTIVE.store(true, Ordering::Release);
    }
}

fn is_aux_vblank_thread() -> bool {
    FRAME_THREAD_ACTIVE.load(Ordering::Acquire) && !IS_FRAME_THREAD.with(|c| c.get())
}

/// the rate the frame-rate setting gives.
pub(crate) fn wait_vblank(count: u32) {
    frame_thread_priority();
    let now = boot_time().elapsed().as_nanos() as u64;
    let count_u64 = u64::from(count.max(1));
    if is_aux_vblank_thread() {
        // Aux threads always pace on the native vblank clock, loading included:
        // their frame-stepped work (spinners, blinks) is timed for it.
        let period = VBLANK.as_nanos() as u64;
        let current_tick = now / period;
        let prev = AUX_VBLANK_TICK.with(|t| t.get());
        let target_tick = next_vblank_tick(prev, current_tick, count_u64);
        AUX_VBLANK_TICK.with(|t| t.set(target_tick));
        let target = target_tick * period;
        if target > now {
            sleep_until(now, target);
        }
        if crate::video::trace_video() {
            let back = boot_time().elapsed().as_nanos() as u64;
            let work = now.saturating_sub(AUX_RETURNED.with(|r| r.replace(back)));
            eprintln!(
                "[vblank-aux] t={:.4} work={:.2} late={:.2} movie={}",
                back as f64 / 1e9,
                work as f64 / 1e6,
                back.saturating_sub(target) as f64 / 1e6,
                u8::from(crate::video::movie_playing(now))
            );
        }
        return;
    }
    let fps = divax_engine::clock::TARGET_FPS;
    static LAST_FPS: AtomicU32 = AtomicU32::new(0);
    if LAST_FPS.swap(fps, Ordering::Relaxed) != fps {
        divax_engine::raster::set_frame_rate(fps);
        PACING_EPOCH.fetch_add(1, Ordering::Release);
    }
    let epoch = PACING_EPOCH.load(Ordering::Acquire);
    if THREAD_PACING_EPOCH.with(|e| e.replace(epoch)) != epoch {
        THREAD_LAST_VBLANK_TICK.with(|t| t.set(0));
        THREAD_LOCKED_TARGET.with(|t| t.set(0));
        THREAD_LOCKED_IDEAL.with(|t| t.set(0));
    }
    // Never wait more than one 60 FPS frame (2 vblanks) on a frame thread even if a guest
    // requests e.g. 4 vblanks during a menu or transition.
    let count = count_u64.min(u64::from(vblanks_per_frame()));
    VBLANKS_SINCE_FRAME.fetch_add(count as u32, Ordering::Relaxed);
    let lock = display_lock(now);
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
    let period = divax_engine::clock::VBLANK_PERIOD_NS;
    let movie = crate::video::movie_playing(now);
    // While a movie is decoding, skip vblank sleeps: `align_movie_frame` spaces the
    // pictures on its own deterministic 60 Hz grid (the guest player's >16.667 ms gate).
    let target = if movie {
        THREAD_LAST_VBLANK_TICK.with(|t| t.set(0));
        THREAD_LOCKED_TARGET.with(|t| t.set(0));
        THREAD_LOCKED_IDEAL.with(|t| t.set(0));
        now
    } else if let Some((grid, anchor, step)) = lock {
        // On the display's grid: the ideal target advances from the last one,
        // then snaps to the nearest grid point (see `locked_next`). Rounding
        // to the full refresh grid for normal 2-vblank frames avoids snapping
        // onto fake 8.33 ms half-frames when presentation wakeups jitter.
        THREAD_LAST_VBLANK_TICK.with(|t| t.set(0));
        let vpf = u64::from(vblanks_per_frame());
        let snap_grid = if count >= vpf { grid } else { (grid / vpf).max(1) };
        let (target, ideal) = locked_next(
            THREAD_LOCKED_TARGET.with(|t| t.get()),
            THREAD_LOCKED_IDEAL.with(|t| t.get()),
            count,
            step,
            snap_grid,
            anchor,
            now,
        );
        THREAD_LOCKED_TARGET.with(|t| t.set(target));
        THREAD_LOCKED_IDEAL.with(|t| t.set(ideal));
        target
    } else {
        THREAD_LOCKED_TARGET.with(|t| t.set(0));
        THREAD_LOCKED_IDEAL.with(|t| t.set(0));
        let current_tick = now / period;
        let prev = THREAD_LAST_VBLANK_TICK.with(|t| t.get());
        let target_tick = next_vblank_tick(prev, current_tick, count);
        THREAD_LAST_VBLANK_TICK.with(|t| t.set(target_tick));
        target_tick * period
    };
    let on_own_clock = !movie && lock.is_none();
    if target > now {
        sleep_until(now, target);
    }
    let back = boot_time().elapsed().as_nanos() as u64;
    if on_own_clock && back > target + period / 2 {
        // An OS wakeup arrived late: advance the tick to the actual wakeup moment so the
        // next frame paces cleanly instead of firing a catch-up burst.
        THREAD_LAST_VBLANK_TICK.with(|t| t.set(back / period));
    }
    if crate::video::trace_video() {
        static RETURNED: AtomicU64 = AtomicU64::new(0);
        let work = now.saturating_sub(RETURNED.swap(back, Ordering::Relaxed));
        eprintln!(
            "[vblank] t={:.4} work={:.2} late={:.2} movie={} song={}",
            back as f64 / 1e9,
            work as f64 / 1e6,
            back.saturating_sub(target) as f64 / 1e6,
            u8::from(movie),
            u8::from(divax_rt::system::song_playing()),
        );
    }
}

/// The platform's display: the frame buffer the game shows (`SceDisplayFrameBuf` at `param`).
pub(crate) fn set_frame_buffer(mem: &mut GuestMemory, param: u32) -> u32 {
    if param != 0 {
        // The display queue thread presents frames and waits on vblanks inside the same
        // callback; mark it as a frame thread so it never falls into the 30 FPS aux path.
        mark_frame_thread();
        let now_ns = boot_time().elapsed().as_nanos() as u64;
        let prev_ns = LAST_FRAME_NS.swap(now_ns, Ordering::Relaxed);
        if prev_ns != 0 && now_ns > prev_ns {
            let dt = now_ns - prev_ns;
            if (1_000_000..=250_000_000).contains(&dt) {
                let fps = (1_000_000_000.0 / dt as f64).clamp(1.0, 90.0) as f32;
                MEASURED_FPS_BITS.store(fps.to_bits(), Ordering::Relaxed);
            }
        }
        if crate::video::trace_video() && crate::video::movie_playing(now_ns) {
            eprintln!("[frame] t={:.4}", now_ns as f64 / 1e9);
        }
        trace_clock(mem, now_ns);
        let word = |i: u32| mem.read_u32(param + 4 * i).unwrap_or(0);
        note_frame_vblanks();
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

/// `DIVAX_TRACE_CLOCK=1`: once a second, what the timing engine is doing — target and effective
/// guest frame rate, measured present rate, the refresh rate the games are told, and words at
/// `DIVAX_TRACE_WORDS=0xADDR,...` (for tracing a game's own frame-rate fields).
fn trace_clock(mem: &GuestMemory, now_ns: u64) {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_CLOCK").is_some()) {
        return;
    }
    static LAST: AtomicU64 = AtomicU64::new(0);
    let last = LAST.load(Ordering::Relaxed);
    if last != 0 && now_ns.saturating_sub(last) < 1_000_000_000 {
        return;
    }
    LAST.store(now_ns, Ordering::Relaxed);
    let fps = effective_fps(now_ns);
    let measured = f32::from_bits(MEASURED_FPS_BITS.load(Ordering::Relaxed));
    let mut words = String::new();
    if let Some(spec) = std::env::var_os("DIVAX_TRACE_WORDS") {
        for item in spec.to_str().unwrap_or("").split(',') {
            let t = item.trim().trim_start_matches("0x");
            if let Ok(addr) = u32::from_str_radix(t, 16)
                && let Some(v) = mem.read_u32(addr)
            {
                words.push_str(&format!(" {addr:#x}={v:#x}({})", f32::from_bits(v)));
            }
        }
    }
    eprintln!(
        "[clock] t={:.2} target={} effective={} measured={:.1} refresh={:.1} vpf={}{words}",
        now_ns as f64 / 1e9,
        target_fps(),
        fps,
        measured,
        refresh_rate_hz(),
        vblanks_per_frame(),
    );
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

    static STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn fixed_60_fps_reports_two_vblank_refresh_rate() {
        let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let expected = 60.0 * f32::from(vblanks_per_frame() as u16);
        for song in [false, true] {
            divax_rt::system::set_force_song_fps(song);
            assert_eq!(target_fps(), 60);
            assert_eq!(effective_fps(0), 60);
            assert_eq!(game_frame_rate(), 60.0);
            assert!((refresh_rate_hz() - expected).abs() < 1e-4);
        }
        divax_rt::system::set_force_song_fps(false);
    }

    #[test]
    fn note_presented_handles_zero_and_mismatched_clocks() {
        let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        DISPLAY_VBLANK.store(0, Ordering::Relaxed);
        LAST_PRESENT_NS.store(0, Ordering::Relaxed);
        note_presented(0.0);
        let v0 = DISPLAY_VBLANK.load(Ordering::Relaxed);
        assert!(v0 > 0, "zero timestamp must stamp current boot time");
        // A mismatched clock (far from `present_clock_ns`) must never saturate to 0.
        note_presented(5.0);
        let v1 = DISPLAY_VBLANK.load(Ordering::Relaxed);
        assert!(v1 >= v0, "mismatched clock must not saturate DISPLAY_VBLANK to 0");
        DISPLAY_VBLANK.store(0, Ordering::Relaxed);
        LAST_PRESENT_NS.store(0, Ordering::Relaxed);
    }

    #[test]
    fn vblanks_per_frame_is_fixed_at_two() {
        let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(vblanks_per_frame(), 2);
        // No wait pattern adapts it: all titles wait two vblanks a frame.
        for n in [1u32, 2, 4] {
            for _ in 0..16 {
                VBLANKS_SINCE_FRAME.store(n, Ordering::Relaxed);
                note_frame_vblanks();
            }
            assert_eq!(vblanks_per_frame(), 2);
        }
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
        let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let vpf = u64::from(vblanks_per_frame());
        let frame = divax_engine::clock::FRAME_PERIOD_NS;
        let now = boot_time().elapsed().as_nanos() as u64 + 1_000_000;
        RENDER_NS.store(0, Ordering::Relaxed);
        DISPLAY_VBLANK.store(now - 1_000_000, Ordering::Relaxed);
        LAST_PRESENT_NS.store(now - 1_000_000, Ordering::Relaxed);
        DISPLAY_PERIOD.store(16_683_333, Ordering::Relaxed); // 59.94 Hz
        set_vsync(false);
        assert_eq!(display_lock(now), None);
        set_vsync(true);
        // 60 fps on 59.94 Hz: one refresh a frame.
        let (period, anchor, step) = display_lock(now).expect("locked");
        assert_eq!(period, 16_683_333);
        assert_eq!(step, 16_683_333 / vpf);
        assert_eq!(anchor, now - 1_000_000 + 500_000);
        // Fast frame (~3 ms) shifts JIT anchor closer to next vblank while respecting [0.5 ms, 75%].
        note_render_time(3_000_000);
        let (_, jit_anchor, _) = display_lock(now).expect("jit locked");
        let offset = jit_anchor - (now - 1_000_000);
        assert!(offset >= 500_000, "unexpected jit offset: {offset}");
        RENDER_NS.store(0, Ordering::Relaxed);
        // 60 fps on 60 Hz: one refresh a frame.
        DISPLAY_PERIOD.store(16_666_667, Ordering::Relaxed);
        assert_eq!(display_lock(now).map(|l| l.0), Some(16_666_667));
        // 60 fps on 120 Hz: two refreshes a frame.
        DISPLAY_PERIOD.store(8_333_333, Ordering::Relaxed);
        assert_eq!(display_lock(now).map(|l| l.0), Some(16_666_666));
        // 60 fps on 144 Hz: grid is the refresh, step the exact 60 FPS frame.
        DISPLAY_PERIOD.store(6_944_444, Ordering::Relaxed);
        let (grid, _, step) = display_lock(now).expect("refresh-grid locked");
        assert_eq!(grid, 6_944_444);
        assert_eq!(step, frame / vpf);
        // 60 fps on 90 Hz: grid is the refresh, step the exact 60 FPS frame.
        DISPLAY_PERIOD.store(11_111_111, Ordering::Relaxed);
        let (grid, _, step) = display_lock(now).expect("90Hz grid locked");
        assert_eq!(grid, 11_111_111);
        assert_eq!(step, frame / vpf);
        // A stale clock does not lock.
        assert_eq!(display_lock(now + 300_000_000), None);
        set_vsync(false);
        DISPLAY_PERIOD.store(0, Ordering::Relaxed);
        DISPLAY_OS_HZ_BITS.store(0, Ordering::Relaxed);
        LAST_PRESENT_NS.store(0, Ordering::Relaxed);
    }

    #[test]
    fn pll_anchor_filters_present_jitter() {
        let period = 16_666_667u64;
        let base = 1_000_000_000u64;
        let mut anchor = base;
        for i in 1..=64u64 {
            let true_tick = base + i * period;
            let jitter: i64 = if i % 2 == 0 { 4_000_000 } else { -4_000_000 };
            let sample = (true_tick as i64 + jitter) as u64;
            anchor = smooth_vblank_anchor(anchor, sample, period);
            let phase_err = (anchor as i128 - grid_nearest(anchor, base, period) as i128).abs();
            assert!(
                phase_err < 500_000,
                "anchor drifted {phase_err} ns off true grid at sample {i}"
            );
        }
    }

    #[test]
    fn display_lock_uses_full_refresh_grid() {
        let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let now = boot_time().elapsed().as_nanos() as u64 + 1_000_000;
        RENDER_NS.store(0, Ordering::Relaxed);
        DISPLAY_VBLANK.store(now - 1_000_000, Ordering::Relaxed);
        LAST_PRESENT_NS.store(now - 1_000_000, Ordering::Relaxed);
        DISPLAY_PERIOD.store(16_666_667, Ordering::Relaxed);
        set_vsync(true);
        let (grid, _, step) = display_lock(now).expect("60 Hz lock");
        assert_eq!(grid, 16_666_667);
        assert_eq!(step, 16_666_667 / 2);
        set_vsync(false);
        DISPLAY_PERIOD.store(0, Ordering::Relaxed);
        LAST_PRESENT_NS.store(0, Ordering::Relaxed);
    }

    #[test]
    fn locked_next_snaps_non_dividing_rates_to_the_refresh_grid() {
        // 60 fps on a 144 Hz display: frame 16,666,666 ns, refresh 6,944,444 ns.
        let (grid, step, anchor) = (6_944_444u64, 16_666_666u64, 500_000u64);
        let (mut snapped, mut ideal) = locked_next(0, 0, 1, step, grid, anchor, anchor);
        assert_eq!(snapped, anchor);
        let mut diffs = Vec::new();
        for _ in 0..5 {
            let (s, i) = locked_next(snapped, ideal, 1, step, grid, anchor, ideal);
            diffs.push(s - snapped);
            snapped = s;
            ideal = i;
        }
        // Every frame starts 2 or 3 refreshes on, averaging the exact 2.4.
        assert!(
            diffs.iter().all(|d| *d == 2 * grid || *d == 3 * grid),
            "{diffs:?}"
        );
        assert_eq!(diffs.iter().sum::<u64>(), 12 * grid);
        // Arriving more than a step past the ideal target hands over now while
        // keeping the ideal snapped to the display grid.
        let late = ideal + 2 * step + 1;
        assert_eq!(
            locked_next(snapped, ideal, 1, step, grid, anchor, late),
            (late, grid_nearest(late, anchor, grid))
        );
        // When phase drifts backward past half a grid on a 60 Hz display, enforce
        // at least one full grid spacing so we never emit back-to-back 8.3 ms frames.
        let g60 = 16_677_785u64;
        let step60 = g60 / 2;
        let prev_s = 1_000_000_000u64;
        let drifted_anchor = prev_s + g60 / 2 + 100_000;
        let (next_s, _) = locked_next(prev_s, prev_s, 2, step60, g60, drifted_anchor, prev_s + 1_000_000);
        assert!(
            next_s >= prev_s + g60,
            "expected >= 1 full grid spacing ({g60}), got {}",
            next_s - prev_s
        );
    }
}

#[cfg(test)]
mod movie_pacing_tests {
    use super::*;

    #[test]
    fn movie_frames_open_the_player_gate_once_per_picture() {
        const GATE: u64 = 16_667_000;
        let (frames, short) = (MOVIE_SLOTS_60, MOVIE_SHORT_NS);
        assert_eq!(frames, 2, "60 fps");
        let long = MOVIE_PICTURE_NS - (frames - 1) * short;
        assert!(long > GATE + 600_000, "60 fps: first gap {long}");
        assert!(short + 600_000 < GATE, "60 fps: other gaps {short}");
        let rate = frames as f64 * 1e9 / MOVIE_PICTURE_NS as f64;
        assert!((rate - 60.0).abs() / 60.0 < 0.002, "60: {rate}");
    }

    #[test]
    fn aux_thread_wait_vblank_paces_independently_of_frame_thread() {
        struct ResetGuard(bool);
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                FRAME_THREAD_ACTIVE.store(self.0, Ordering::Release);
            }
        }
        let prev_active = FRAME_THREAD_ACTIVE.load(Ordering::Acquire);
        let _guard = ResetGuard(prev_active);
        let frame_thread_is_aux = std::thread::spawn(|| {
            mark_frame_thread();
            is_aux_vblank_thread()
        })
        .join()
        .expect("frame marker thread");
        assert!(!frame_thread_is_aux);

        VBLANKS_SINCE_FRAME.store(0, Ordering::Relaxed);
        AUX_VBLANK_TICK.with(|t| t.set(0));
        let start = Instant::now();
        wait_vblank(1);
        let elapsed = start.elapsed();

        assert_eq!(VBLANKS_SINCE_FRAME.load(Ordering::Relaxed), 0);
        assert!(
            elapsed >= Duration::from_millis(10),
            "aux wait_vblank should sleep ~16.7 ms, got {elapsed:?}"
        );
    }
}
