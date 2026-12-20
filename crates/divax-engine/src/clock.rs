//! Real-time, drift-free frame-rate estimator shared across all platforms (`Linux`, `macOS`,
//! `Windows`, `Android`).
//!
//! Solves three problems seen at 60 / 120 / unlimited FPS:
//! - **Menu / pause / load spikes:** Intervals longer than [`PAUSE_THRESHOLD_NS`] are ignored
//!   and reset the sample window instead of pulling the measured rate down toward 10 Hz.
//! - **Single-frame jitter:** A median over the last [`WINDOW`] usable frame intervals rejects
//!   isolated GPU or OS wake-up spikes before smoothing.
//! - **Real-time game speed on fixed targets:** When targeting 60 or 120 FPS and the host holds
//!   within ±3% of the target, the reported rate locks cleanly to the exact target (no shimmer).
//!   If the host drops meaningfully below the target (e.g. 85 FPS on a 120 FPS target, or after
//!   returning from a pause menu), the reported rate tracks the true measured cadence so
//!   `timeScale` (`60 / fps`) and `getDelta` (`30 / fps`) stay locked to 1× wall-clock time.

/// Maximum usable frame interval before treating the gap as a pause, menu, or load screen.
pub const PAUSE_THRESHOLD_NS: u64 = 250_000_000; // 250 ms (4 FPS)

/// Minimum usable frame interval (rejects back-to-back burst submissions).
const MIN_INTERVAL_NS: u64 = 1_000_000; // 1 ms (1000 FPS)

/// Sliding window size for median outlier rejection.
const WINDOW: usize = 9;

/// Hysteresis/lock band around fixed targets: within ±3% snaps to the exact target Hz.
const LOCK_BAND: f32 = 0.03;

/// Floor for reported frame rate (prevents runaway deltas during extreme stalls).
const MIN_REPORTED_HZ: f32 = 20.0;

/// Smooth real-time frame clock.
pub struct FrameClock {
    last_ns: u64,
    samples: [u64; WINDOW],
    len: usize,
    cursor: usize,
    smoothed_hz: f32,
    initialized: bool,
    last_mode: u32,
}

impl Default for FrameClock {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameClock {
    pub const fn new() -> Self {
        Self {
            last_ns: 0,
            samples: [0; WINDOW],
            len: 0,
            cursor: 0,
            smoothed_hz: 60.0,
            initialized: false,
            last_mode: 0,
        }
    }

    /// Clear transient timing state (called on pause, menu return, or mode change).
    pub fn reset_origin(&mut self) {
        self.last_ns = 0;
        self.len = 0;
        self.cursor = 0;
    }

    /// Notify the clock when the effective target mode changes (e.g. menu `60` ↔ song `120`/`0`).
    /// Returns `true` when a mode transition occurred so callers can also reset vblank pacing.
    pub fn set_mode(&mut self, effective_fps: u32) -> bool {
        if self.last_mode == effective_fps {
            return false;
        }
        self.last_mode = effective_fps;
        self.reset_origin();
        if effective_fps > 0 {
            // Seed with the target rate only before we have a real measurement, or when leaving
            // a slower menu cadence back into a higher fixed song rate.
            self.smoothed_hz = effective_fps as f32;
        }
        true
    }

    /// Record a presented frame timestamp (monotonic nanoseconds) and return the updated
    /// smoothed real-time FPS (clamped to `[MIN_REPORTED_HZ, ceiling_hz]`).
    pub fn note_frame(&mut self, now_ns: u64, ceiling_hz: f32) -> f32 {
        let ceiling = ceiling_hz.clamp(MIN_REPORTED_HZ, 1000.0);
        if self.last_ns == 0 || now_ns <= self.last_ns {
            self.last_ns = now_ns;
            return self.smoothed_hz.clamp(MIN_REPORTED_HZ, ceiling);
        }
        let dt_ns = now_ns - self.last_ns;
        self.last_ns = now_ns;

        // Ignore menu / pause / loading gaps so returning to gameplay never triggers slow motion.
        if dt_ns > PAUSE_THRESHOLD_NS {
            self.len = 0;
            self.cursor = 0;
            return self.smoothed_hz.clamp(MIN_REPORTED_HZ, ceiling);
        }
        if dt_ns < MIN_INTERVAL_NS {
            return self.smoothed_hz.clamp(MIN_REPORTED_HZ, ceiling);
        }

        self.samples[self.cursor] = dt_ns;
        self.cursor = (self.cursor + 1) % WINDOW;
        if self.len < WINDOW {
            self.len += 1;
        }

        let median_ns = self.median_ns();
        let median_hz = (1_000_000_000.0 / median_ns as f64) as f32;
        let clamped_hz = median_hz.clamp(MIN_REPORTED_HZ, ceiling);

        if !self.initialized {
            self.smoothed_hz = clamped_hz;
            self.initialized = true;
        } else {
            // Converge faster when dropping significantly or jumping to a new steady rate,
            // while keeping gentle smoothing against minor frame-to-frame noise.
            let rel = (clamped_hz - self.smoothed_hz).abs() / self.smoothed_hz.max(1.0);
            let alpha = if rel > 0.15 { 0.35 } else { 0.15 };
            self.smoothed_hz += (clamped_hz - self.smoothed_hz) * alpha;
        }
        self.smoothed_hz.clamp(MIN_REPORTED_HZ, ceiling)
    }

    /// The current smoothed real-time present cadence (Hz).
    pub fn measured_hz(&self, ceiling_hz: f32) -> f32 {
        let ceiling = ceiling_hz.clamp(MIN_REPORTED_HZ, 1000.0);
        self.smoothed_hz.clamp(MIN_REPORTED_HZ, ceiling)
    }

    /// The frame rate to report to the game's `timeScale` / `getDelta` engine for `effective_fps`:
    /// - `0` (unlimited): exact smoothed real-time cadence.
    /// - `30`: always exact `30.0` (native Vita clock).
    /// - `60` / `120` / other fixed: locked to exact `target` when within ±3%, otherwise follows
    ///   `measured_hz.min(target)` so real-time speed never slows down under load or after a menu.
    pub fn game_rate(&self, effective_fps: u32, ceiling_hz: f32) -> f32 {
        match effective_fps {
            0 => self.measured_hz(ceiling_hz),
            30 => 30.0,
            fps => {
                let target = fps as f32;
                let measured = self.measured_hz(ceiling_hz.max(target));
                if !self.initialized || self.len < 3 {
                    return target;
                }
                if (measured - target).abs() <= target * LOCK_BAND {
                    target
                } else if measured < target {
                    measured
                } else {
                    target
                }
            }
        }
    }

    fn median_ns(&self) -> u64 {
        let mut buf = [0u64; WINDOW];
        buf[..self.len].copy_from_slice(&self.samples[..self.len]);
        let slice = &mut buf[..self.len];
        slice.sort_unstable();
        slice[self.len / 2]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_hz(c: &mut FrameClock, start_ns: u64, hz: f64, frames: usize, ceiling: f32) -> u64 {
        let step = (1_000_000_000.0 / hz).round() as u64;
        let mut t = start_ns;
        for _ in 0..frames {
            c.note_frame(t, ceiling);
            t += step;
        }
        t
    }

    #[test]
    fn locks_fixed_60_and_120_within_band() {
        let mut c = FrameClock::new();
        c.set_mode(60);
        push_hz(&mut c, 1_000_000, 59.94, 20, 480.0);
        assert_eq!(c.game_rate(60, 480.0), 60.0);

        c.set_mode(120);
        push_hz(&mut c, 1_000_000, 119.88, 20, 480.0);
        assert_eq!(c.game_rate(120, 480.0), 120.0);
    }

    #[test]
    fn tracks_real_rate_when_fixed_120_drops_to_90() {
        let mut c = FrameClock::new();
        c.set_mode(120);
        push_hz(&mut c, 1_000_000, 90.0, 40, 480.0);
        let rate = c.game_rate(120, 480.0);
        assert!(
            (rate - 90.0).abs() < 2.0,
            "expected ~90 Hz real-time rate, got {rate}"
        );
    }

    #[test]
    fn ignores_pause_and_menu_gaps_without_slowdown() {
        let mut c = FrameClock::new();
        c.set_mode(60);
        let t = push_hz(&mut c, 1_000_000, 60.0, 20, 480.0);
        assert_eq!(c.game_rate(60, 480.0), 60.0);
        // Simulate a 2-second pause/menu gap followed by normal 60 FPS frames.
        let after_pause = t + 2_000_000_000;
        c.note_frame(after_pause, 480.0);
        assert_eq!(c.game_rate(60, 480.0), 60.0);
        push_hz(&mut c, after_pause + 16_666_667, 60.0, 10, 480.0);
        assert_eq!(c.game_rate(60, 480.0), 60.0);
    }

    #[test]
    fn rejects_isolated_spike_and_tracks_unlimited() {
        let mut c = FrameClock::new();
        c.set_mode(0);
        let t = push_hz(&mut c, 1_000_000, 180.0, 15, 480.0);
        // Single 80 ms hitch must not collapse median-filtered unlimited rate.
        let after = t + 80_000_000;
        c.note_frame(after, 480.0);
        push_hz(&mut c, after + 5_555_555, 180.0, 3, 480.0);
        let rate = c.game_rate(0, 480.0);
        assert!(rate > 165.0, "spike pulled unlimited rate too low: {rate}");
    }

    #[test]
    fn submission_rate_above_panel_rate_is_not_clamped() {
        // A 120 FPS target on a 60 Hz panel: the guest still submits 120 frames/s
        // (half dropped at present). The measured rate must stay 120, or the game's
        // delta scale (30 / fps) doubles and characters run at 2x speed.
        let mut c = FrameClock::new();
        c.set_mode(120);
        push_hz(&mut c, 1_000_000, 120.0, 30, 480.0);
        assert_eq!(c.game_rate(120, 60.0), 120.0);
    }

    #[test]
    fn mode_switch_resets_origin_cleanly() {
        let mut c = FrameClock::new();
        assert!(c.set_mode(120));
        assert!(!c.set_mode(120));
        assert!(c.set_mode(60));
        assert_eq!(c.game_rate(60, 480.0), 60.0);
        assert!(c.set_mode(120));
        assert_eq!(c.game_rate(120, 480.0), 120.0);
    }
}
