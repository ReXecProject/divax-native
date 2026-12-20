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
/// Target display frame rate (`0` = unlimited, `30` = native Vita, `60` = 60 fps, ...).
static TARGET_FPS: AtomicU32 = AtomicU32::new(60);
static MEASURED_FPS_BITS: AtomicU32 = AtomicU32::new(60.0f32.to_bits());
static FRAME_CLOCK: std::sync::Mutex<divax_engine::clock::FrameClock> =
    std::sync::Mutex::new(divax_engine::clock::FrameClock::new());
static LOCKED_TARGET: AtomicU64 = AtomicU64::new(0);
static LAST_FRAME_NS: AtomicU64 = AtomicU64::new(0);
static LAST_VBLANK_TICK: AtomicU64 = AtomicU64::new(0);

/// The most frames a second "unlimited" gives: the ceiling of the measured rate. The refresh
/// rate reported to the game follows the *measured* rate (see [`refresh_rate_hz`]), so the cap
/// only bounds pacing, never what the game is told.
const UNLIMITED_CAP: u32 = 480;

/// Vertical blanks the game waits between two frames it shows: 1 for a game made for 60 FPS,
/// 2 for one made for 30. A frame rate setting is a rate of the game's frames, so a vblank lasts
/// `1 / (fps × this)` and the refresh rate the game is told is `fps × this`: every supported
/// game is a 30 FPS Vita title calling `sceDisplayWaitVblankStartMulti(2)`, so starting at 2
/// ensures games that cache `sceDisplayGetRefreshRate()` once on frame 1 (Project DIVA F and
/// F 2nd) compute the true frame rate from the very first frame. Switches to 1 only if a pure
/// one-vblank game runs at least 10 one-vblank frames in 16 with zero two-vblank frames.
static VBLANKS_PER_FRAME: AtomicU32 = AtomicU32::new(2);
/// Vblanks waited since the last frame was shown.
static VBLANKS_SINCE_FRAME: AtomicU32 = AtomicU32::new(0);
/// The last frames' vblank counts, four bits each (newest lowest).
static VBLANK_HISTORY: AtomicU64 = AtomicU64::new(0);

/// Vertical blanks the game waits a frame (1..=4).
pub fn vblanks_per_frame() -> u32 {
    VBLANKS_PER_FRAME.load(Ordering::Relaxed)
}

/// A frame was shown: the vblanks waited since the last one count toward the game's rhythm.
fn note_frame_vblanks() {
    let n = VBLANKS_SINCE_FRAME.swap(0, Ordering::Relaxed);
    if n == 0 {
        return;
    }
    let n = u64::from(n.min(4));
    let history = (VBLANK_HISTORY.load(Ordering::Relaxed) << 4) | n;
    VBLANK_HISTORY.store(history, Ordering::Relaxed);
    let mut counts = [0u32; 5];
    for i in 0..16 {
        counts[((history >> (4 * i)) & 0xf) as usize] += 1;
    }
    let cur = VBLANKS_PER_FRAME.load(Ordering::Relaxed);
    if cur == 2 && counts[2] == 0 && counts[1] >= 10 {
        VBLANKS_PER_FRAME.store(1, Ordering::Relaxed);
        LAST_VBLANK_TICK.store(0, Ordering::Relaxed);
        eprintln!("[display] a 60 FPS game (one vblank a frame): frame rates follow it");
    } else if cur == 1 && counts[1] == 0 && counts[2] >= 10 {
        VBLANKS_PER_FRAME.store(2, Ordering::Relaxed);
        LAST_VBLANK_TICK.store(0, Ordering::Relaxed);
        eprintln!("[display] a 30 FPS game (two vblanks a frame): frame rates follow it");
    }
}

/// Set the target display frame rate (`0` = unlimited).
pub fn set_target_fps(fps: u32) {
    TARGET_FPS.store(fps, Ordering::Relaxed);
    LAST_VBLANK_TICK.store(0, Ordering::Relaxed);
    LOCKED_TARGET.store(0, Ordering::Relaxed);
    LOCKED_IDEAL.store(0, Ordering::Relaxed);
    if let Ok(mut clock) = FRAME_CLOCK.lock() {
        clock.set_mode(fps);
    }
}

/// Current target display frame rate (`0` = unlimited).
pub fn target_fps() -> u32 {
    TARGET_FPS.load(Ordering::Relaxed)
}

/// The frame rate in force now, by what the guest is doing (Phase 3 clock
/// separation): a song follows the target rate, because the song and rhythm
/// clocks run off real time (the music), not off the vblank count; a movie
/// too, its pictures spaced by [`align_movie_frame`] at any rate. Everywhere
/// else — menus, previews, results — the guest ticks at its native cadence
/// (60 guest frames a second): menu and transition animations step per guest
/// frame, so ticking them at the target rate would run them at the target's
/// speed (the Phase 1 artefact), and the host simply shows each guest frame
/// for as many refreshes as the display gives it. F/F2nd never tick the PV
/// song clock, so for them a long-running music voice (the song BGM) is the
/// song signal instead ([`divax_native::music_playing`]). The game's own
/// 30 fps setting always means its native clock.
fn effective_fps(now: u64) -> u32 {
    let fps = target_fps();
    if fps == 30 {
        return 30;
    }
    if divax_rt::system::song_playing()
        || divax_native::music_playing()
        || crate::video::movie_playing(now)
    {
        fps
    } else {
        // Guest frames a second, whatever the waits-per-frame rhythm: the
        // setting's 60 has always meant 60 guest frames, split over however
        // many vblanks the guest waits between them.
        60
    }
}

pub(crate) fn refresh_rate_hz() -> f32 {
    match effective_fps(boot_time().elapsed().as_nanos() as u64) {
        30 => 59.940_05,
        0 => (measured_fps() * vblanks_per_frame() as f32).clamp(60.0, 960.0),
        fps => (fps * vblanks_per_frame()) as f32,
    }
}

/// The present cadence measured from shown frames, as a sane Hz value.
fn measured_fps() -> f32 {
    f32::from_bits(MEASURED_FPS_BITS.load(Ordering::Relaxed)).clamp(1.0, UNLIMITED_CAP as f32)
}

/// With VSync on and the display period known, the physical panel refresh rate (Hz) caps
/// unlimited cadence so bursty queue submissions never spike `MEASURED_FPS_BITS`.
fn vsync_display_hz() -> Option<f32> {
    if !VSYNC.load(Ordering::Relaxed) {
        return None;
    }
    let period = DISPLAY_PERIOD.load(Ordering::Relaxed);
    if period == 0 {
        return None;
    }
    Some((1_000_000_000.0 / period as f64) as f32).map(|hz| hz.clamp(24.0, UNLIMITED_CAP as f32))
}

/// The frame rate the guest is actually ticking at now (Hz). Uses [`divax_engine::clock::FrameClock`]
/// so unlimited FPS follows the median-filtered real-time cadence, 30 FPS keeps the native Vita
/// clock, and 60 / 120 FPS lock exactly to target when within ±3% while seamlessly tracking real
/// rate underneath target (no slow motion under load or after returning from a menu).
pub fn game_frame_rate() -> f32 {
    let eff = effective_fps(boot_time().elapsed().as_nanos() as u64);
    let ceiling = vsync_display_hz().unwrap_or(UNLIMITED_CAP as f32);
    match FRAME_CLOCK.lock() {
        Ok(clock) => clock.game_rate(eff, ceiling),
        Err(e) => e.into_inner().game_rate(eff, ceiling),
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

/// A frame reached the screen at `media_seconds` (`CACurrentMediaTime`, the mach clock): a
/// vertical blank of the display. Pacing follows these, so with VSync on the game's frames start
/// in step with the display instead of drifting against it (which shows a repeated or skipped
/// frame every time the two clocks slip a refresh apart).
pub fn note_presented(media_seconds: f64) {
    // `media_seconds` is on the clock the platform reports presentation on
    // (`platform::present_clock_ns`).
    let boot_now = boot_time().elapsed().as_nanos() as u64;
    let media_now = crate::platform::present_clock_ns();
    let shown = (media_seconds * 1e9) as u64;
    let at = boot_now.saturating_sub(media_now.saturating_sub(shown));
    let previous = DISPLAY_VBLANK.swap(at, Ordering::Relaxed);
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
    let gap = at.saturating_sub(previous);
    if previous == 0 || gap > 100_000_000 {
        // The first frame, or after a pause: start over.
        if let Ok(mut h) = HISTORY.lock() {
            h.shown.clear();
            h.shown.push_back(at);
        }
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
    if usable.len() < 16 {
        return;
    }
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
/// 120 on a 59.94005 Hz display (119.8801) and 60 on 59.94 alike.
fn locked_frame_fits(locked: u64, frame: u64) -> bool {
    locked.abs_diff(frame) * 1000 <= frame * 30
}

/// The last locked wait's ideal (unsnapped) target; `0` = none. Ideal targets
/// advance by the exact per-wait step and are snapped to the grid in
/// [`locked_next`], so a non-dividing rate keeps its exact average instead of
/// accumulating the grid's rounding.
static LOCKED_IDEAL: AtomicU64 = AtomicU64::new(0);

/// The next locked target and its ideal: from the previous pair, the ideal
/// advances `count` steps from the last ideal, then snaps to the nearest grid
/// point (never behind the last snapped target's half-step). A wait that
/// arrives more than a step past its ideal target hands over now and resyncs
/// the ideal to now, instead of sleeping through the next grid point.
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
        return (now, now);
    }
    let target = grid_nearest(wanted, anchor, grid).max(prev_snapped + grid / 2);
    (target, wanted)
}

fn display_lock(now: u64, fps: u32) -> Option<(u64, u64, u64)> {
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
    // The display refresh a whole number of frames per refresh (120 on 60 Hz):
    // pace at the game's rate on the refresh grid, subdividing the refresh,
    // instead of rounding the frame up to a whole refresh (which capped 120
    // at the display's 60 and made the lock never engage). Round to the nearest
    // whole number: ceil() turns 2x8.333 ms into 3 when the refresh period is one
    // nanosecond over 16.666 ms, making the lock flap between modes every frame.
    let per_refresh = ((refresh + frame / 2) / frame.max(1)).max(1);
    // (grid quantum per frame, ideal step per frame)
    let (quantum, ideal) = if per_refresh > 1 && frame * per_refresh == refresh {
        (frame, frame)
    } else if per_refresh > 1
        && refresh.abs_diff(frame * per_refresh) * 1000 <= refresh * 9
        && refresh.abs_diff(frame * per_refresh) * 1000 <= frame * 9
    {
        (frame, frame)
    } else {
        let refreshes = ((frame + refresh / 2) / refresh).max(1);
        let locked = refreshes * refresh;
        if locked_frame_fits(locked, frame) {
            (locked, locked)
        } else if frame > refresh {
            // No whole number of refreshes fits, but frames are slower than
            // refreshes: snap each frame to its nearest refresh (above).
            (refresh, frame)
        } else {
            return None;
        }
    };
    let locked = quantum;
    static JIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let jit = *JIT.get_or_init(|| std::env::var_os("DIVAX_JIT_PACING").is_none_or(|v| v != "0"));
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
    Some((locked / vpf, vblank + after_vblank, ideal / vpf))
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
    const SPIN: u64 = 120_000;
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

/// Frames per movie picture at `fps`, and the gap between the ones after the first.
fn movie_frames(fps: u32) -> (u64, u64) {
    let frames = ((u64::from(fps) * MOVIE_PICTURE_NS + 500_000_000) / 1_000_000_000).max(2);
    (frames, 15_000_000 / (frames - 1))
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
    mark_frame_thread();
    let now = boot_time().elapsed().as_nanos() as u64;
    // Always align on a 60 Hz slot grid (two slots per 29.97 fps picture): at 120 FPS or
    // unlimited the picture's slots would be 5 ms or less apart, closer than a frame's
    // work, so scheduling slips and the guest's own 16.667 ms picture threshold fires at
    // the wrong slot — the movie desyncs, stutters, or runs fast. On the 60 Hz grid the
    // slots are 15 ms and 18.4 ms apart, either side of that threshold, at any target.
    let fps = match effective_fps(now) {
        30 => 0,
        _ => 60,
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
/// Whether loading-screen vblank waits are bypassed while assets unpack from disk.
fn fast_load_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var_os("DIVAX_FAST_LOAD") {
        Some(v) => v != "0",
        None => !cfg!(any(target_os = "android", target_vendor = "uwp")),
    })
}

/// Whether the main frame-submission thread is active; once started, any other guest thread
/// calling `wait_vblank` (such as a background movie/sync thread) paces independently on the
/// hardware 59.94 Hz vblank clock without disturbing the main thread's frame counters or lock state.
static FRAME_THREAD_ACTIVE: AtomicBool = AtomicBool::new(false);

thread_local! {
    static IS_FRAME_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static AUX_VBLANK_TICK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static AUX_RETURNED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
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
        let fast_load = fast_load_enabled()
            && !divax_rt::system::song_playing()
            && !crate::video::movie_playing(now)
            && crate::prefetch::loading_io_active();
        if fast_load {
            AUX_VBLANK_TICK.with(|t| t.set(0));
            return;
        }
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
    // Unlimited still stops at the cap the measured clock can follow, so the refresh rate
    // the game scales its timing by always matches the frames it really gets.
    let fps = match effective_fps(now) {
        0 => vsync_display_hz()
            .map(|hz| (hz.round() as u32).clamp(30, UNLIMITED_CAP))
            .unwrap_or(UNLIMITED_CAP),
        fps => fps,
    };
    // The tick counts periods of the rate in force; when that changes (a song starts or ends),
    // the last tick is in other units, so counting starts again.
    static LAST_FPS: AtomicU32 = AtomicU32::new(0);
    if LAST_FPS.swap(fps, Ordering::Relaxed) != fps {
        // Surfaces are kept for a time, counted in frames at this rate.
        divax_engine::raster::set_frame_rate(fps);
        LAST_VBLANK_TICK.store(0, Ordering::Relaxed);
        LOCKED_TARGET.store(0, Ordering::Relaxed);
        LOCKED_IDEAL.store(0, Ordering::Relaxed);
        if let Ok(mut clock) = FRAME_CLOCK.lock() {
            clock.set_mode(effective_fps(now));
        }
    }
    let count = count_u64;
    VBLANKS_SINCE_FRAME.fetch_add(count as u32, Ordering::Relaxed);
    let fast_load = fast_load_enabled()
        && !divax_rt::system::song_playing()
        && !crate::video::movie_playing(now)
        && crate::prefetch::loading_io_active();
    // Locked to the display when VSync is on and its rate fits; the game's own 30 fps keeps the
    // Vita's clock.
    let lock = if fps == 30 || fast_load {
        None
    } else {
        display_lock(now, fps)
    };
    static LOCKED: AtomicBool = AtomicBool::new(false);
    if !fast_load && LOCKED.swap(lock.is_some(), Ordering::Relaxed) != lock.is_some() {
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
        1_000_000_000 / (u64::from(fps) * u64::from(vblanks_per_frame()))
    };
    // While loading assets or playing a movie, skip vblank sleeps so spinner loops run at full speed.
    let target = if fast_load || (fps != 30 && crate::video::movie_playing(now)) {
        LAST_VBLANK_TICK.store(0, Ordering::Relaxed);
        LOCKED_TARGET.store(0, Ordering::Relaxed);
        LOCKED_IDEAL.store(0, Ordering::Relaxed);
        now
    } else if let Some((grid, anchor, step)) = lock {
        // On the display's grid: the ideal target advances from the last one,
        // then snaps to the nearest grid point (see `locked_next`). Rounding
        // to the grid absorbs the small error of the measured period, so the
        // frames never slip a refresh.
        LAST_VBLANK_TICK.store(0, Ordering::Relaxed);
        let (target, ideal) = locked_next(
            LOCKED_TARGET.load(Ordering::Relaxed),
            LOCKED_IDEAL.load(Ordering::Relaxed),
            count,
            step,
            grid,
            anchor,
            now,
        );
        LOCKED_TARGET.store(target, Ordering::Relaxed);
        LOCKED_IDEAL.store(ideal, Ordering::Relaxed);
        target
    } else {
        LOCKED_TARGET.store(0, Ordering::Relaxed);
        LOCKED_IDEAL.store(0, Ordering::Relaxed);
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
        let _prev_ns = LAST_FRAME_NS.swap(now_ns, Ordering::Relaxed);
        // Submission cadence, not the panel's: at a 120 FPS target on a 60 Hz panel the
        // guest still submits 120 frames a second (half are dropped at present), and
        // clamping the measurement to the panel rate would report 60 FPS, doubling the
        // guest's delta scale (2x character speed). The cap is the pacing ceiling only.
        let ema = match FRAME_CLOCK.lock() {
            Ok(mut clock) => clock.note_frame(now_ns, UNLIMITED_CAP as f32),
            Err(e) => e.into_inner().note_frame(now_ns, UNLIMITED_CAP as f32),
        };
        MEASURED_FPS_BITS.store(ema.to_bits(), Ordering::Relaxed);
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
    fn refresh_rate_scales_with_target_fps() {
        let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let vblanks = f32::from(vblanks_per_frame() as u16);
        // No song has ticked yet in this process: menus tick at the guest's
        // native cadence whatever the setting (Phase 3 clock separation —
        // frame-stepped menu animation must not change speed with the setting).
        for (fps, expected) in [
            (30, 59.940_05f32),
            (60, 60.0 * vblanks),
            (120, 60.0 * vblanks),
            (0, 60.0 * vblanks),
        ] {
            set_target_fps(fps);
            let got = refresh_rate_hz();
            assert!((got - expected).abs() < 1e-4, "menu fps={fps} got={got}");
        }
        // While a song plays, the setting is the rate.
        divax_rt::system::song_tick();
        for (fps, expected) in [
            (30, 59.940_05f32),
            (60, 60.0 * vblanks),
            (120, 120.0 * vblanks),
        ] {
            set_target_fps(fps);
            let got = refresh_rate_hz();
            assert!((got - expected).abs() < 1e-4, "song fps={fps} got={got}");
        }
        set_target_fps(0);
        let got = refresh_rate_hz();
        assert!((60.0..=960.0).contains(&got), "unlimited got={got}");
        set_target_fps(60);
    }

    #[test]
    fn vblanks_default_to_two_and_adapt_on_clean_runs() {
        let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(vblanks_per_frame(), 2);
        // Ten one-vblank frames with no two-vblank frame switches to 1.
        for _ in 0..16 {
            VBLANKS_SINCE_FRAME.store(1, Ordering::Relaxed);
            note_frame_vblanks();
        }
        assert_eq!(vblanks_per_frame(), 1);
        // Ten two-vblank frames with no one-vblank frame switches back to 2.
        for _ in 0..16 {
            VBLANKS_SINCE_FRAME.store(2, Ordering::Relaxed);
            note_frame_vblanks();
        }
        assert_eq!(vblanks_per_frame(), 2);
        VBLANK_HISTORY.store(0, Ordering::Relaxed);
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
        let now = boot_time().elapsed().as_nanos() as u64 + 1_000_000;
        RENDER_NS.store(0, Ordering::Relaxed);
        DISPLAY_VBLANK.store(now - 1_000_000, Ordering::Relaxed);
        DISPLAY_PERIOD.store(16_683_333, Ordering::Relaxed); // 59.94 Hz
        set_vsync(false);
        assert_eq!(display_lock(now, 60), None);
        set_vsync(true);
        // 60 fps on 59.94 Hz: one refresh a frame.
        let (period, anchor, step) = display_lock(now, 60).expect("locked");
        assert_eq!(period, 16_683_333 / vpf);
        assert_eq!(step, 16_683_333 / vpf);
        assert_eq!(anchor, now - 1_000_000 + 500_000);
        // Fast frame (~3 ms) shifts JIT anchor closer to next vblank while respecting [0.5 ms, 75%].
        note_render_time(3_000_000);
        let (_, jit_anchor, _) = display_lock(now, 60).expect("jit locked");
        let offset = jit_anchor - (now - 1_000_000);
        assert!(
            offset >= 500_000,
            "unexpected jit offset: {offset}"
        );
        RENDER_NS.store(0, Ordering::Relaxed);
        // A 120 Hz display locks 120 (and 60) exactly; on 59.94 Hz 120 does not
        // fit a whole number of refreshes, so it paces on the game's own clock.
        DISPLAY_PERIOD.store(8_333_333, Ordering::Relaxed);
        assert_eq!(display_lock(now, 120).map(|l| l.0), Some(8_333_333 / vpf));
        // A rate slower than the refresh that fits no whole number of
        // refreshes locks on the refresh grid itself: 90 fps on 120 Hz
        // frames land 1 or 2 refreshes apart, averaging the exact rate.
        let (grid, _, step) = display_lock(now, 90).expect("refresh-grid locked");
        assert_eq!(grid, 8_333_333 / vpf);
        assert_eq!(step, 11_111_111 / vpf);
        // 60 fps on 144 Hz: grid is the refresh, step the exact frame.
        DISPLAY_PERIOD.store(6_944_444, Ordering::Relaxed);
        let (grid, _, step) = display_lock(now, 60).expect("refresh-grid locked");
        assert_eq!(grid, 6_944_444 / vpf);
        assert_eq!(step, 16_666_666 / vpf);
        // Faster than the refresh with no exact subdivision (120 on 90 Hz)
        // still paces on the game's own clock.
        DISPLAY_PERIOD.store(11_111_111, Ordering::Relaxed);
        assert_eq!(display_lock(now, 120), None);
        // 60 fps on 120 Hz: two refreshes a frame (the whole frame period).
        DISPLAY_PERIOD.store(8_333_333, Ordering::Relaxed);
        assert_eq!(display_lock(now, 60).map(|l| l.0), Some(16_666_666 / vpf));
        // A stale clock does not lock.
        assert_eq!(display_lock(now + 300_000_000, 60), None);
        set_vsync(false);
        DISPLAY_PERIOD.store(0, Ordering::Relaxed);
        DISPLAY_OS_HZ_BITS.store(0, Ordering::Relaxed);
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
        // Arriving more than a step past the ideal target hands over now and
        // resyncs the ideal to now.
        let late = ideal + 2 * step + 1;
        assert_eq!(
            locked_next(snapped, ideal, 1, step, grid, anchor, late),
            (late, late)
        );
    }
}

#[cfg(test)]
mod movie_pacing_tests {
    use super::*;

    #[test]
    fn movie_frames_open_the_player_gate_once_per_picture() {
        const GATE: u64 = 16_667_000;
        for (fps, want) in [(60, 2), (120, 4), (240, 8), (UNLIMITED_CAP, 16)] {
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
