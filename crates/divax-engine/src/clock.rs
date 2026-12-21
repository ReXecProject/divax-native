//! Pure, deterministic 60 FPS timing contract shared across all platforms and all three games.
//!
//! Every supported Project DIVA title (`PCSB01007` Diva X, `PCSB00554` Diva F 2nd, `PCSB00419`
//! Diva F) is built on the Vita's native 30 FPS step (two 59.94005 Hz vblanks per frame).
//! Running strictly at a fixed **60 FPS** eliminates all variable-rate drift, menu flicker,
//! post-menu 30 FPS slow-motion, and video/audio desynchronization:
//! - `fps = 60.0` (`getFps`)
//! - `timeScale = 60.0 / 60.0 = 1.0` (`getTimeScale`)
//! - `delta = raw_delta * (30.0 / 60.0) = raw_delta * 0.5` (`getDelta`)

/// The single fixed target frame rate for all three titles in every phase (menus, selections,
/// character screens, loading, movies, and songs).
pub const TARGET_FPS: u32 = 60;

/// Fixed target frame rate as `f32`.
pub const TARGET_FPS_F32: f32 = 60.0;

/// Native Vita frame-rate reference that every title's eboot step is built on.
pub const NATIVE_REF_FPS: f32 = 30.0;

/// Legacy 60 FPS reference used by `Engine::getTimeScale()` (`60.0 / fps`).
pub const TIME_SCALE_REF_FPS: f32 = 60.0;

/// Fixed vblank period for a 60 FPS frame waiting two vblanks (`1 / 120 s` = `8.333 ms`).
pub const VBLANK_PERIOD_NS: u64 = 1_000_000_000 / (TARGET_FPS as u64 * 2);

/// Fixed frame period (`1 / 60 s` = `16.667 ms`).
pub const FRAME_PERIOD_NS: u64 = 1_000_000_000 / TARGET_FPS as u64;

/// Deterministic 60 FPS frame clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct FrameClock;

impl FrameClock {
    pub const fn new() -> Self {
        Self
    }

    /// Always returns the fixed target frame rate (`60.0`).
    #[inline]
    pub const fn game_rate(&self) -> f32 {
        TARGET_FPS_F32
    }

    /// Exact eboot delta multiplier relative to the native 30 FPS step (`30.0 / 60.0 = 0.5`).
    #[inline]
    pub const fn delta_scale_30() -> f32 {
        NATIVE_REF_FPS / TARGET_FPS_F32
    }

    /// Exact eboot `Engine::getTimeScale()` value (`60.0 / 60.0 = 1.0`).
    #[inline]
    pub const fn time_scale_60() -> f32 {
        TIME_SCALE_REF_FPS / TARGET_FPS_F32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_60_fps_contract_is_exact() {
        let clock = FrameClock::new();
        assert_eq!(clock.game_rate(), 60.0);
        assert_eq!(FrameClock::delta_scale_30(), 0.5);
        assert_eq!(FrameClock::time_scale_60(), 1.0);
        assert_eq!(FRAME_PERIOD_NS, 16_666_666);
        assert_eq!(VBLANK_PERIOD_NS, 8_333_333);
    }
}
