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

/// Project DIVA X: read the raw engine delta multiplier (`0x8100_53b8`) from
/// `*(u32*)0x814f_756c` (`+0x1c`, `+0x2c`, `+0x30`, `+0x34`).
fn raw_delta_x(m: &GuestMemory) -> f32 {
    let base = m.read_u32(0x814f_756c).unwrap_or(0);
    if base == 0 {
        return 0.0;
    }
    let base_dt = m.read_u32(base + 0x1c).map(f32::from_bits).unwrap_or(0.0);
    if m.read_u8(base + 0x2c).unwrap_or(0) == 0 {
        return base_dt;
    }
    let num = m.read_u32(base + 0x30).map(f32::from_bits).unwrap_or(0.0);
    let den = m.read_u32(base + 0x34).map(f32::from_bits).unwrap_or(1.0);
    let ratio = num / den;
    let mult = if ratio >= 1.0 { ratio } else { 1.0 };
    mult * base_dt
}

/// Project DIVA X: `getDelta()` (`0x8100_53b8`) scaled from its native 30 FPS step to the live
/// frame rate (`30 / fps`), fixing 2× speed menus, timers, and transitions at 60 FPS.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_810053b8(c: &mut Cpu, m: &mut GuestMemory) {
    let raw = raw_delta_x(m);
    let dt = raw * (30.0 / rate());
    record_delta(&X_LAST_RAW, &X_LAST_SCALED, raw, dt);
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
    let mul = raw_delta_x(m);
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / rate();
    c.set_s(0, (mul * scale * field4).to_bits());
}

/// Project DIVA X: delta-step helper (`0x813dad30`) that hardcoded `2.0f32` (`60 / 30`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_813dad30(c: &mut Cpu, m: &mut GuestMemory) {
    let this = c.r[0];
    let mul = raw_delta_x(m);
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / rate();
    c.set_s(0, (mul * scale * field4).to_bits());
}

/// Project DIVA X: `g_813dad50` returns `0.0` if `den < 0.001`, otherwise multiplies
/// `getDelta() * getTimeScale() * *(f32*)(this + 4) * (num / den)`. Use the raw delta so it is
/// not double-scaled by our `g_810053b8` hook.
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
    if den < 0.001 {
        c.set_s(0, 0.0f32.to_bits());
        return;
    }
    let this = c.r[0];
    let mul = raw_delta_x(m);
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / rate();
    let num = m.read_u32(base + 0x30).map(f32::from_bits).unwrap_or(0.0);
    c.set_s(0, (mul * scale * field4 * (num / den)).to_bits());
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

/// Read a title's raw engine delta multiplier from its global timing struct (`+0xc`, `+0x18`, `+0x1c`, `+0x20`).
fn raw_delta(m: &GuestMemory, base: u32) -> f32 {
    let base_dt = m.read_u32(base + 0xc).map(f32::from_bits).unwrap_or(0.0);
    if m.read_u8(base + 0x18).unwrap_or(0) == 0 {
        return base_dt;
    }
    let num = m.read_u32(base + 0x1c).map(f32::from_bits).unwrap_or(0.0);
    let den = m.read_u32(base + 0x20).map(f32::from_bits).unwrap_or(1.0);
    let ratio = num / den;
    let mult = if ratio >= 1.0 { ratio } else { 1.0 };
    mult * base_dt
}

/// Project DIVA F 2nd: `getDelta()` (`0x8100_ae7a`) scaled from its native 30 FPS step to the
/// live frame rate (`30 / fps`), fixing 2× speed timers and cutscenes at 60 FPS.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_8100ae7a(c: &mut Cpu, m: &mut GuestMemory) {
    let raw = raw_delta(m, 0x8178_7b18);
    let dt = raw * (30.0 / rate());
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
    let mul = raw_delta(m, 0x8178_7b18);
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / rate();
    c.set_s(0, (mul * scale * field4).to_bits());
}

/// Project DIVA F 2nd: delta-step helper (`0x8158e368`) that hardcoded `2.0f32` (`60 / 30`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_8158e368(c: &mut Cpu, m: &mut GuestMemory) {
    let this = c.r[0];
    let mul = raw_delta(m, 0x8178_7b18);
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / rate();
    c.set_s(0, (mul * scale * field4).to_bits());
}

/// Project DIVA F 2nd: `g_8158e3a8` multiplies `getDelta() * getTimeScale() * *(f32*)(this + 4) *
/// (g_8100c5e6() / g_8100ae6c())`. Use the raw delta so it is not double-scaled.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_8158e3a8(c: &mut Cpu, m: &mut GuestMemory) {
    let this = c.r[0];
    crate::guest::call(c, m, 0x8100_ae6c | 1, &[this]);
    let denom = f32::from_bits(c.s(0));
    if denom < 0.001 {
        c.set_s(0, 0.0f32.to_bits());
        return;
    }
    let mul = raw_delta(m, 0x8178_7b18);
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / rate();
    crate::guest::call(c, m, 0x8100_c5e6 | 1, &[this]);
    let num = f32::from_bits(c.s(0));
    crate::guest::call(c, m, 0x8100_ae6c | 1, &[this]);
    let denom = f32::from_bits(c.s(0));
    c.set_s(0, (mul * scale * field4 * (num / denom)).to_bits());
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
fn raw_delta_81013d00(m: &GuestMemory) -> f32 {
    raw_delta(m, 0x816e_7228)
}

/// Project DIVA f: `getDelta()` (`0x8101_3d00`) scaled from its native 30 FPS step to the live
/// frame rate (`30 / fps`), fixing 2× speed fades and cutscenes at 60 FPS.
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_81013d00(c: &mut Cpu, m: &mut GuestMemory) {
    let raw = raw_delta_81013d00(m);
    let dt = raw * (30.0 / rate());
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
    let mul = raw_delta_81013d00(m);
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / rate();
    c.set_s(0, (mul * scale * field4).to_bits());
}

/// Project DIVA f: delta-step helper (`0x814de848`) that hardcoded `2.0f32` (`60 / 30`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_814de848(c: &mut Cpu, m: &mut GuestMemory) {
    let this = c.r[0];
    let mul = raw_delta_81013d00(m);
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / rate();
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
}
