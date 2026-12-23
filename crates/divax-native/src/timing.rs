//! The engine's frame-rate accessors, answered from the timing engine instead of the one-shot
//! value the guest caches at start-up.
//!
//! All three titles have the same pair of engine helpers: one returns the frame rate (`fps`) and
//! one returns the time scale relative to the native 60 FPS clock (`60 / fps`). The guest writes
//! the pair once while initializing (from `sceDisplayGetRefreshRate() * 0.5`) and never updates
//! them again. These replacements ask the native timing engine for the fixed 60 FPS rate every
//! time, so the game's own clock stays deterministic and in real time across menus, songs, and
//! movies.

use divax_rt::{Cpu, GuestMemory};
use std::sync::atomic::{AtomicU32, Ordering};

/// Last non-zero `(raw, scaled)` values returned by `getDelta()` for Diva X (`0x8100_53b8`),
/// Diva F (`0x8101_3d00`), and Diva F 2nd (`0x8100_ae7a`). All three titles pause/transition by
/// saving `getDelta()`, calling `setDelta(0.0)`, and later restoring `setDelta(saved)`; without
/// unscaling here, every song entry or pause/resume halves `base_dt` (`1.0 → 0.5 → 0.25 → ...`).
static X_LAST_RAW: AtomicU32 = AtomicU32::new(0);
static X_LAST_SCALED: AtomicU32 = AtomicU32::new(0);
static F_LAST_RAW: AtomicU32 = AtomicU32::new(0);
static F_LAST_SCALED: AtomicU32 = AtomicU32::new(0);
static F2_LAST_RAW: AtomicU32 = AtomicU32::new(0);
static F2_LAST_SCALED: AtomicU32 = AtomicU32::new(0);

fn record_delta(raw_slot: &AtomicU32, scaled_slot: &AtomicU32, raw: f32, dt: f32) {
    if raw > 0.0 {
        raw_slot.store(raw.to_bits(), Ordering::Relaxed);
        scaled_slot.store(dt.to_bits(), Ordering::Relaxed);
    }
}

fn unscale_delta(raw_slot: &AtomicU32, scaled_slot: &AtomicU32, v_bits: u32) -> u32 {
    if v_bits != 0 && v_bits == scaled_slot.load(Ordering::Relaxed) {
        let raw = raw_slot.load(Ordering::Relaxed);
        if raw != 0 {
            return raw;
        }
    }
    v_bits
}

/// The rate the guest is actually ticking at right now (Hz).
fn rate() -> f32 {
    let hz = (crate::kernel::platform().frame_rate)();
    let hz = if hz.is_finite() && hz >= 1.0 { hz } else { 60.0 };
    trace(hz);
    hz
}

fn trace(hz: f32) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_CLOCK").is_some()) {
        return;
    }
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let Ok(mut last) = LAST.lock() else { return };
    let now = std::time::Instant::now();
    if last.is_some_and(|l| now.duration_since(l).as_millis() < 1000) {
        return;
    }
    *last = Some(now);
    eprintln!("[timing] game fps {hz:.1} · time scale {:.4}", 60.0 / hz);
}

fn set_fps(c: &mut Cpu) {
    c.set_s(0, rate().to_bits());
}

fn set_time_scale(c: &mut Cpu) {
    c.set_s(0, (60.0 / rate()).to_bits());
}

/// Project DIVA X: `Engine::getFps()` (`0x81042d2e`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_81042d2e(c: &mut Cpu, _: &mut GuestMemory) {
    set_fps(c);
}

/// Project DIVA X: `Engine::getTimeScale()` (`0x81042d42`), `60 / fps`.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_81042d42(c: &mut Cpu, _: &mut GuestMemory) {
    set_time_scale(c);
}

/// Real-time catch-up multiplier when the guest's catch-up flag is enabled (`base + 0x2c` in
/// Diva X, `base + 0x18` in Diva F / F 2nd). Uses live `fps / den` instead of the stale `30.0`
/// nominal FPS field so drops between 30 and 60 FPS compensate properly.
fn catchup_mult(fps: f32, den: f32) -> f32 {
    if den > 0.001 {
        (fps / den).clamp(1.0, 2.0)
    } else {
        1.0
    }
}

/// Time-source ratio step replacing `getTimeScale() * (nominal_fps / measured_fps)` =
/// `60.0 / measured_fps`. Never drops below `1.0` on 8 ms catch-up burst frames (which caused
/// transient `0.5×` slow motion in Diva X) and caps upward catch-up at `2.0` (30 FPS real time)
/// so loading/F12 hitches never teleport animations.
fn time_source_ratio_step(den: f32) -> Option<f32> {
    if den < 0.001 {
        None
    } else {
        Some((60.0 / den).clamp(1.0, 2.0))
    }
}

/// Return address inside Diva X's `g_8120efde` AET updater where `s18` came from
/// `this->time_source_24->vtable[2]()`.
const DIVAX_AET_UPDATE_LR: u32 = 0x8120_f01d;

/// Return address inside Diva X's `g_81042358` where `base+0x24`/`base+0x28` counts how many
/// times `task+0x75` tasks (`RobMgr`, character/3D motion) step this frame. At 60 FPS, returning
/// the halved `0.5` delta alternates `base+0x28` between `0` and `1`, skipping `RobMgr` every
/// other frame and running 3D characters at 30 Hz (0.5× slow motion) while `getTimeScale()` and
/// `g_813dad50()` are already scaled to `1.0`.
const DIVAX_TASK_ACCUM_LR: u32 = 0x8104_23a9;

/// Check whether `vtable[2]` is one of Diva X's 60-FPS-scaled `TimeSource::getStep()` methods
/// (as opposed to a fixed-step source like `0x813e_5a38` that returns raw `*(f32*)(this + 8)`).
fn is_scaled_time_source_fn(entry: u32) -> bool {
    matches!(
        entry & !1,
        0x813d_ad04 | 0x813d_ad30 | 0x813d_ad50 | 0x813e_49a0 | 0x810f_30d8 | 0x810f_31dc
    )
}

fn divax_get_delta_unscaled(lr: u32, m: &GuestMemory, obj: u32) -> bool {
    if lr != DIVAX_AET_UPDATE_LR {
        return false;
    }
    let ts = m.read_u32(obj.wrapping_add(0x24)).unwrap_or(0);
    if ts == 0 {
        return false;
    }
    let vtable = m.read_u32(ts).unwrap_or(0);
    let entry = if vtable != 0 {
        m.read_u32(vtable.wrapping_add(8)).unwrap_or(0)
    } else {
        0
    };
    is_scaled_time_source_fn(entry)
}

/// Read Diva X's raw engine delta multiplier from the timing struct at `base`.
fn raw_delta_x_struct(m: &GuestMemory, base: u32, fps: f32) -> f32 {
    if base == 0 {
        return 0.0;
    }
    let base_dt = m.read_u32(base + 0x1c).map(f32::from_bits).unwrap_or(0.0);
    if m.read_u8(base + 0x2c).unwrap_or(0) == 0 {
        return base_dt;
    }
    let den = m.read_u32(base + 0x34).map(f32::from_bits).unwrap_or(0.0);
    catchup_mult(fps, den) * base_dt
}

/// Project DIVA X: read the raw engine delta multiplier (`0x8100_53b8`) from
/// `*(u32*)0x814f_756c` (`+0x1c`, `+0x2c`, `+0x34`).
fn raw_delta_x_at(m: &GuestMemory, fps: f32) -> f32 {
    let base = m.read_u32(0x814f_756c).unwrap_or(0);
    raw_delta_x_struct(m, base, fps)
}

/// Compute Diva X `getDelta()` (`0x8100_53b8`), skipping scaling for `g_81042358`'s task-step
/// accumulator (so `task+0x75` / `RobMgr` runs every 60 Hz frame instead of every other frame) and
/// for `g_8120efde` when its `time_source_24` already returned a 60 FPS-scaled step.
fn divax_get_delta(m: &GuestMemory, base: u32, lr: u32, obj: u32, fps: f32) -> (f32, f32, bool) {
    let raw = raw_delta_x_struct(m, base, fps);
    if lr == DIVAX_TASK_ACCUM_LR || divax_get_delta_unscaled(lr, m, obj) {
        (raw, raw, false)
    } else {
        (raw, raw * (30.0 / fps), true)
    }
}

/// Project DIVA X: `getDelta()` (`0x8100_53b8`) scaled from its native 30 FPS step to the live
/// frame rate (`30 / fps`), fixing 2× speed menus, timers, and transitions at 60 FPS.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_810053b8(c: &mut Cpu, m: &mut GuestMemory) {
    let base = m.read_u32(0x814f_756c).unwrap_or(0);
    let (raw, dt, record) = divax_get_delta(m, base, c.r[14], c.r[5], rate());
    if record {
        record_delta(&X_LAST_RAW, &X_LAST_SCALED, raw, dt);
    }
    c.set_s(0, dt.to_bits());
}

/// Project DIVA X: `setDelta()` (`0x8100_5398`), writes `*(f32*)(*(u32*)0x814f_756c + 0x20)`.
/// Restores the unscaled raw delta when the game passes back the scaled value saved from
/// `getDelta()` across pauses or transitions.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_81005398(c: &mut Cpu, m: &mut GuestMemory) {
    let base = m.read_u32(0x814f_756c).unwrap_or(0);
    if base != 0 {
        let out_bits = unscale_delta(&X_LAST_RAW, &X_LAST_SCALED, c.s(0));
        crate::guest::abi::write_u32(c, m, base + 0x20, out_bits);
    }
}

/// Project DIVA X: `g_813dad04` multiplies `getDelta() * getTimeScale() * *(f32*)(this + 4)`.
/// Use the raw delta so it is not double-scaled by our `g_810053b8` hook.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_813dad04(c: &mut Cpu, m: &mut GuestMemory) {
    let this = c.r[0];
    let fps = rate();
    let mul = raw_delta_x_at(m, fps);
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / fps;
    c.set_s(0, (mul * scale * field4).to_bits());
}

/// Project DIVA X: delta-step helper (`0x813dad30`) that hardcoded `2.0f32` (`60 / 30`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_813dad30(c: &mut Cpu, m: &mut GuestMemory) {
    let this = c.r[0];
    let fps = rate();
    let mul = raw_delta_x_at(m, fps);
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / fps;
    c.set_s(0, (mul * scale * field4).to_bits());
}

fn trace_divax_struct(m: &GuestMemory, base: u32, den: f32, step: f32, field4: f32, out: f32) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_CLOCK").is_some()) {
        return;
    }
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let Ok(mut last) = LAST.lock() else { return };
    let now = std::time::Instant::now();
    if last.is_some_and(|l| now.duration_since(l).as_millis() < 1000) {
        return;
    }
    *last = Some(now);
    let base_dt = m.read_u32(base + 0x1c).map(f32::from_bits).unwrap_or(0.0);
    let pending = m.read_u32(base + 0x20).map(f32::from_bits).unwrap_or(0.0);
    let catchup = m.read_u8(base + 0x2c).unwrap_or(0);
    let num = m.read_u32(base + 0x30).map(f32::from_bits).unwrap_or(0.0);
    eprintln!(
        "[timing-x] base=0x{base:08x} dt={base_dt:.4} pending={pending:.4} catchup={catchup} num={num:.2} den={den:.2} step={step:.4} field4={field4:.4} out={out:.4} song={}",
        u8::from(divax_rt::system::song_playing()),
    );
}

/// Project DIVA X: `g_813dad50` returns `0.0` if `den < 0.001`, otherwise multiplies
/// `getDelta() * getTimeScale() * *(f32*)(this + 4) * (num / den)`. Because `num` (`+0x30`)
/// stays frozen at the Vita's `30.0` nominal FPS while `den` (`+0x34`) measures live FPS,
/// `scale * (num / den)` simplifies to `60.0 / den` (clamped to `[1.0, 2.0]`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_813dad50(c: &mut Cpu, m: &mut GuestMemory) {
    let base = m.read_u32(0x814f_756c).unwrap_or(0);
    if base == 0 {
        c.set_s(0, 0.0f32.to_bits());
        return;
    }
    let den = m.read_u32(base + 0x34).map(f32::from_bits).unwrap_or(0.0);
    let Some(step) = time_source_ratio_step(den) else {
        c.set_s(0, 0.0f32.to_bits());
        return;
    };
    let this = c.r[0];
    let mul = raw_delta_x_struct(m, base, rate());
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let out = mul * field4 * step;
    trace_divax_struct(m, base, den, step, field4, out);
    c.set_s(0, out.to_bits());
}

/// Project DIVA F 2nd: `Engine::getFps()` (`0x8100c53c`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_8100c53c(c: &mut Cpu, _: &mut GuestMemory) {
    set_fps(c);
}

/// Project DIVA F 2nd: `Engine::getTimeScale()` (`0x8100c54a`), `60 / fps`.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_8100c54a(c: &mut Cpu, _: &mut GuestMemory) {
    set_time_scale(c);
}

/// Read a title's raw engine delta multiplier from its global timing struct (`+0xc`, `+0x18`, `+0x20`).
fn raw_delta_at(m: &GuestMemory, base: u32, fps: f32) -> f32 {
    let base_dt = m.read_u32(base + 0xc).map(f32::from_bits).unwrap_or(0.0);
    if m.read_u8(base + 0x18).unwrap_or(0) == 0 {
        return base_dt;
    }
    let den = m.read_u32(base + 0x20).map(f32::from_bits).unwrap_or(0.0);
    catchup_mult(fps, den) * base_dt
}

/// Project DIVA F 2nd: `getDelta()` (`0x8100_ae7a`) scaled from its native 30 FPS step to the
/// live frame rate (`30 / fps`), fixing 2× speed timers and cutscenes at 60 FPS.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_8100ae7a(c: &mut Cpu, m: &mut GuestMemory) {
    let fps = rate();
    let raw = raw_delta_at(m, 0x8178_7b18, fps);
    let dt = raw * (30.0 / fps);
    record_delta(&F2_LAST_RAW, &F2_LAST_SCALED, raw, dt);
    c.set_s(0, dt.to_bits());
}

/// Project DIVA F 2nd: `setDelta()` (`0x8100_c598`), writes `*(f32*)(0x8178_7b18 + 0xd8)`.
/// Restores the unscaled raw delta when the game passes back the scaled value saved from
/// `getDelta()` across pauses or transitions.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_8100c598(c: &mut Cpu, m: &mut GuestMemory) {
    let out_bits = unscale_delta(&F2_LAST_RAW, &F2_LAST_SCALED, c.s(0));
    crate::guest::abi::write_u32(c, m, 0x8178_7b18 + 0xd8, out_bits);
}

/// Project DIVA F 2nd: `g_8158e31c` multiplies `getDelta() * getTimeScale() * *(f32*)(this + 4)`.
/// Use the raw delta so it is not double-scaled by our `g_8100ae7a` hook.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_8158e31c(c: &mut Cpu, m: &mut GuestMemory) {
    let this = c.r[0];
    let fps = rate();
    let mul = raw_delta_at(m, 0x8178_7b18, fps);
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / fps;
    c.set_s(0, (mul * scale * field4).to_bits());
}

/// Project DIVA F 2nd: delta-step helper (`0x8158e368`) that hardcoded `2.0f32` (`60 / 30`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_8158e368(c: &mut Cpu, m: &mut GuestMemory) {
    let this = c.r[0];
    let fps = rate();
    let mul = raw_delta_at(m, 0x8178_7b18, fps);
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / fps;
    c.set_s(0, (mul * scale * field4).to_bits());
}

/// Project DIVA F 2nd: `g_8158e3a8` multiplies `getDelta() * getTimeScale() * *(f32*)(this + 4) *
/// (g_8100c5e6() / g_8100ae6c())`. Because `0x8178_7b18 + 0x1c` stays frozen at `30.0` while
/// `+0x20` measures live FPS, `scale * (num / denom)` simplifies to `60.0 / denom` (clamped).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_8158e3a8(c: &mut Cpu, m: &mut GuestMemory) {
    let denom = m
        .read_u32(0x8178_7b18 + 0x20)
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let Some(step) = time_source_ratio_step(denom) else {
        c.set_s(0, 0.0f32.to_bits());
        return;
    };
    let this = c.r[0];
    let mul = raw_delta_at(m, 0x8178_7b18, rate());
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    c.set_s(0, (mul * field4 * step).to_bits());
}

/// Project DIVA f: `Engine::getFps()` (`0x810156a6`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_810156a6(c: &mut Cpu, _: &mut GuestMemory) {
    set_fps(c);
}

/// Project DIVA f: `Engine::getTimeScale()` (`0x810156b4`), `60 / fps`.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_810156b4(c: &mut Cpu, _: &mut GuestMemory) {
    set_time_scale(c);
}

/// Project DIVA f: read the raw engine delta multiplier (`0x8101_3d00`) from `0x816e_7228`.
fn raw_delta_81013d00(m: &GuestMemory, fps: f32) -> f32 {
    raw_delta_at(m, 0x816e_7228, fps)
}

/// Project DIVA f: `getDelta()` (`0x8101_3d00`) scaled from its native 30 FPS step to the live
/// frame rate (`30 / fps`), fixing 2× speed fades and cutscenes at 60 FPS.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_81013d00(c: &mut Cpu, m: &mut GuestMemory) {
    let fps = rate();
    let raw = raw_delta_81013d00(m, fps);
    let dt = raw * (30.0 / fps);
    record_delta(&F_LAST_RAW, &F_LAST_SCALED, raw, dt);
    c.set_s(0, dt.to_bits());
}

/// Project DIVA f: `setDelta()` (`0x8101_5712`), writes `*(f32*)(0x816e_7228 + 0xe8)`.
/// Restores the unscaled raw delta when the game passes back the scaled value saved from
/// `getDelta()` across pauses or transitions.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_81015712(c: &mut Cpu, m: &mut GuestMemory) {
    let out_bits = unscale_delta(&F_LAST_RAW, &F_LAST_SCALED, c.s(0));
    crate::guest::abi::write_u32(c, m, 0x816e_7228 + 0xe8, out_bits);
}

/// Project DIVA f: `g_814de7e4` multiplies `getDelta() * getTimeScale() * *(f32*)(this + 4)`.
/// Use the raw delta so it is not double-scaled by our `g_81013d00` hook.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_814de7e4(c: &mut Cpu, m: &mut GuestMemory) {
    let this = c.r[0];
    let fps = rate();
    let mul = raw_delta_81013d00(m, fps);
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / fps;
    c.set_s(0, (mul * scale * field4).to_bits());
}

/// Project DIVA f: delta-step helper (`0x814de848`) that hardcoded `2.0f32` (`60 / 30`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_814de848(c: &mut Cpu, m: &mut GuestMemory) {
    let this = c.r[0];
    let fps = rate();
    let mul = raw_delta_81013d00(m, fps);
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / fps;
    c.set_s(0, (mul * scale * field4).to_bits());
}

/// The timing accessors each title uses, keyed by title ID.
pub fn engine_for(title_id: &str) -> &'static [(u32, divax_rt::exec::GuestFn)] {
    match title_id {
        "PCSB01007" => &[
            (0x8104_2d2e, g_81042d2e),
            (0x8104_2d42, g_81042d42),
            (0x8100_53b8, g_810053b8),
            (0x8100_5398, g_81005398),
            (0x813d_ad04, g_813dad04),
            (0x813d_ad30, g_813dad30),
            (0x813d_ad50, g_813dad50),
        ],
        "PCSB00554" => &[
            (0x8100_c53c, g_8100c53c),
            (0x8100_c54a, g_8100c54a),
            (0x8100_ae7a, g_8100ae7a),
            (0x8100_c598, g_8100c598),
            (0x8158_e31c, g_8158e31c),
            (0x8158_e368, g_8158e368),
            (0x8158_e3a8, g_8158e3a8),
        ],
        "PCSB00419" => &[
            (0x8101_56a6, g_810156a6),
            (0x8101_56b4, g_810156b4),
            (0x8101_3d00, g_81013d00),
            (0x8101_5712, g_81015712),
            (0x814d_e7e4, g_814de7e4),
            (0x814d_e848, g_814de848),
        ],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_title_replaces_both_timing_accessors() {
        let mut seen = std::collections::BTreeSet::new();
        for (id, expected) in [("PCSB01007", 7), ("PCSB00554", 7), ("PCSB00419", 6)] {
            let set = engine_for(id);
            assert_eq!(set.len(), expected, "{id}");
            for (address, _) in set {
                assert!(seen.insert(*address), "duplicate address {address:#010x}");
            }
        }
    }

    #[test]
    fn set_delta_unscales_saved_get_delta_across_pause_cycles() {
        let raw_slot = AtomicU32::new(0);
        let scaled_slot = AtomicU32::new(0);
        let mut raw = 1.0_f32;
        for _ in 0..5 {
            let scaled = raw * 0.5;
            record_delta(&raw_slot, &scaled_slot, raw, scaled);
            // Pause writes 0.0 (must stay 0.0).
            assert_eq!(unscale_delta(&raw_slot, &scaled_slot, 0.0_f32.to_bits()), 0);
            // Resume restores the saved scaled value (must unscale back to 1.0).
            let restored = f32::from_bits(unscale_delta(&raw_slot, &scaled_slot, scaled.to_bits()));
            assert_eq!(restored, 1.0);
            raw = restored;
        }
    }

    #[test]
    fn time_source_ratio_uses_live_measured_fps_instead_of_stale_nominal() {
        let field4 = 1.5_f32;
        let eval = |mul: f32, f4: f32, den: f32| {
            time_source_ratio_step(den).map_or(0.0, |step| mul * f4 * step)
        };
        // At 60 FPS with stale nominal 30.0, step is 60/60 = 1.0 (not 30/60 = 0.5).
        assert_eq!(eval(1.0, field4, 60.0), field4);
        // At 120 FPS (8.3 ms catch-up burst frame), step floors at 1.0 so motion never halves.
        assert_eq!(eval(1.0, field4, 120.0), field4);
        // At 45 FPS, step scales smoothly by 60/45.
        let at_45 = eval(1.0, field4, 45.0);
        assert!((at_45 - (60.0 / 45.0) * field4).abs() < 1e-6);
        // At 5 FPS, step clamps to 2.0 to prevent teleporting on hitches.
        assert_eq!(eval(1.0, field4, 5.0), 2.0 * field4);
        // Below 0.001 FPS, returns 0.0.
        assert_eq!(eval(1.0, field4, 0.0), 0.0);
    }

    #[test]
    fn raw_delta_x_catchup_uses_live_rate_ratio() {
        let mut m = GuestMemory::new(0x1000).unwrap();
        let base = 0x100_u32;
        m.write_u32(base + 0x1c, 1.0_f32.to_bits()).unwrap();
        m.write_u8(base + 0x2c, 1).unwrap();
        // Stale nominal 30.0 at +0x30 must be ignored; live measured 45.0 at +0x34 drives catch-up.
        m.write_u32(base + 0x30, 30.0_f32.to_bits()).unwrap();
        m.write_u32(base + 0x34, 45.0_f32.to_bits()).unwrap();
        let dt = raw_delta_x_struct(&m, base, 60.0);
        assert!((dt - 60.0 / 45.0).abs() < 1e-6);
        // Guard against near-zero denominator and clamp large drops to 2.0.
        m.write_u32(base + 0x34, 0.0_f32.to_bits()).unwrap();
        assert_eq!(raw_delta_x_struct(&m, base, 60.0), 1.0);
        m.write_u32(base + 0x34, 5.0_f32.to_bits()).unwrap();
        assert_eq!(raw_delta_x_struct(&m, base, 60.0), 2.0);
        // Flag clear returns base_dt directly.
        m.write_u8(base + 0x2c, 0).unwrap();
        assert_eq!(raw_delta_x_struct(&m, base, 60.0), 1.0);
    }

    #[test]
    fn raw_delta_f2_catchup_uses_live_rate_ratio() {
        let mut m = GuestMemory::new(0x1000).unwrap();
        let base = 0x200_u32;
        m.write_u32(base + 0xc, 1.0_f32.to_bits()).unwrap();
        m.write_u8(base + 0x18, 1).unwrap();
        m.write_u32(base + 0x1c, 30.0_f32.to_bits()).unwrap();
        m.write_u32(base + 0x20, 45.0_f32.to_bits()).unwrap();
        let dt = raw_delta_at(&m, base, 60.0);
        assert!((dt - 60.0 / 45.0).abs() < 1e-6);
    }

    #[test]
    fn divax_get_delta_avoids_double_halving_aet_with_time_source() {
        let mut m = GuestMemory::new(0x1000).unwrap();
        let base = 0x100_u32;
        let obj = 0x300_u32;
        m.write_u32(base + 0x1c, 1.0_f32.to_bits()).unwrap();
        m.write_u8(base + 0x2c, 0).unwrap();

        // Normal caller gets 0.5 at 60 FPS and records pause/resume state.
        let (_, normal_dt, normal_rec) = divax_get_delta(&m, base, 0x8105_7a4b, obj, 60.0);
        assert_eq!(normal_dt, 0.5);
        assert!(normal_rec);

        // g_8120efde with NULL time_source_24 still gets 0.5.
        m.write_u32(obj + 0x24, 0).unwrap();
        let (_, aet_null_dt, aet_null_rec) =
            divax_get_delta(&m, base, DIVAX_AET_UPDATE_LR, obj, 60.0);
        assert_eq!(aet_null_dt, 0.5);
        assert!(aet_null_rec);

        // g_8120efde with a 60-FPS-scaled time_source_24 (`g_813dad50`) gets raw unscaled 1.0
        // without recording pause/resume state.
        let ts = 0x400_u32;
        let vt = 0x480_u32;
        m.write_u32(obj + 0x24, ts).unwrap();
        m.write_u32(ts, vt).unwrap();
        m.write_u32(vt + 8, 0x813d_ad51).unwrap();
        let (_, aet_ts_dt, aet_ts_rec) = divax_get_delta(&m, base, DIVAX_AET_UPDATE_LR, obj, 60.0);
        assert_eq!(aet_ts_dt, 1.0);
        assert!(!aet_ts_rec);

        // g_8120efde with a fixed/unscaled time_source_24 (`0x813e5a38`) must still be halved
        // to 0.5 at 60 FPS so menu transitions do not run at 2× speed.
        m.write_u32(vt + 8, 0x813e_5a39).unwrap();
        let (_, aet_fixed_dt, aet_fixed_rec) =
            divax_get_delta(&m, base, DIVAX_AET_UPDATE_LR, obj, 60.0);
        assert_eq!(aet_fixed_dt, 0.5);
        assert!(aet_fixed_rec);

        // Paused (base_dt == 0.0) stays 0.0 even for AET with a scaled time_source_24.
        m.write_u32(vt + 8, 0x813d_ad51).unwrap();
        m.write_u32(base + 0x1c, 0.0_f32.to_bits()).unwrap();
        let (_, paused_dt, paused_rec) = divax_get_delta(&m, base, DIVAX_AET_UPDATE_LR, obj, 60.0);
        assert_eq!(paused_dt, 0.0);
        assert!(!paused_rec);

        // g_81042358's task-step accumulator (`RobMgr` / `task+0x75`) gets raw 1.0 at 60 FPS so
        // 3D characters update every frame (60 Hz) instead of every other frame (30 Hz), and 0.0
        // when paused, without clobbering pause/resume delta recording.
        m.write_u32(base + 0x1c, 1.0_f32.to_bits()).unwrap();
        let (_, task_dt, task_rec) = divax_get_delta(&m, base, DIVAX_TASK_ACCUM_LR, obj, 60.0);
        assert_eq!(task_dt, 1.0);
        assert!(!task_rec);
        m.write_u32(base + 0x1c, 0.0_f32.to_bits()).unwrap();
        let (_, task_paused_dt, task_paused_rec) =
            divax_get_delta(&m, base, DIVAX_TASK_ACCUM_LR, obj, 60.0);
        assert_eq!(task_paused_dt, 0.0);
        assert!(!task_paused_rec);
    }
}
