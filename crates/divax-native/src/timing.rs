//! The engine's frame-rate accessors, answered from the timing engine instead of the one-shot
//! value the guest caches at start-up.
//!
//! All three titles have the same pair of engine helpers: one returns the frame rate (`fps`) and
//! one returns the time scale relative to the native 60 FPS clock (`60 / fps`). The guest writes
//! the pair once while initializing (from `sceDisplayGetRefreshRate() * 0.5`) and never updates
//! them again. That is exact on a fixed console refresh, but at "unlimited" the frame cadence is
//! whatever the host can render; a stale value makes per-frame accumulators advance too fast (or
//! too slow). These replacements ask the native timing engine for the rate in force every time,
//! so the game's own clock stays in real time at 60, 120 and unlimited alike.

use divax_rt::{Cpu, GuestMemory};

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

/// Replace engine step helpers that multiply `base_mul(this) * (60 / 30) * *(f32*)(this + 4)`
/// with a hardcoded `2.0f32` so they scale by the live `60 / fps` clock instead.
fn scaled_step(c: &mut Cpu, m: &mut GuestMemory, mul_helper: u32) {
    let this = c.r[0];
    crate::guest::call(c, m, mul_helper | 1, &[this]);
    let mul = f32::from_bits(c.s(0));
    let field4 = m
        .read_u32(this.wrapping_add(4))
        .map(f32::from_bits)
        .unwrap_or(0.0);
    let scale = 60.0 / rate();
    c.set_s(0, (mul * scale * field4).to_bits());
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

/// Project DIVA F 2nd: delta-step helper (`0x8158e368`) that hardcoded `2.0f32` (`60 / 30`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_8158e368(c: &mut Cpu, m: &mut GuestMemory) {
    scaled_step(c, m, 0x8100_ae7a);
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

/// Project DIVA f: delta-step helper (`0x814de848`) that hardcoded `2.0f32` (`60 / 30`).
///
/// # Safety
/// Called by generated code with its CPU and memory.
#[unsafe(no_mangle)]
pub unsafe fn g_814de848(c: &mut Cpu, m: &mut GuestMemory) {
    scaled_step(c, m, 0x8101_3d00);
}

/// The timing accessors each title uses, keyed by title ID.
pub fn engine_for(title_id: &str) -> &'static [(u32, divax_rt::exec::GuestFn)] {
    match title_id {
        "PCSB01007" => &[
            (0x8104_2d2e, g_81042d2e),
            (0x8104_2d42, g_81042d42),
        ],
        "PCSB00554" => &[
            (0x8100_c53c, g_8100c53c),
            (0x8100_c54a, g_8100c54a),
            (0x8158_e368, g_8158e368),
        ],
        "PCSB00419" => &[
            (0x8101_56a6, g_810156a6),
            (0x8101_56b4, g_810156b4),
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
        for id in ["PCSB01007", "PCSB00554", "PCSB00419"] {
            let set = engine_for(id);
            assert!(set.len() >= 2, "{id}");
            for (address, _) in set {
                assert!(seen.insert(*address), "duplicate address {address:#010x}");
            }
        }
    }
}
