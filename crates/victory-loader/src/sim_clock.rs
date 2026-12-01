//! Dynamic Low-FPS Sub-Stepping Physics Clock (`VICTORY_SIM_SUBSTEP=1`).
//!
//! Decouples game simulation time from variable render frame rates:
//! - Prevents the slow-motion effect when real FPS drops below 15 FPS by splitting large
//!   real-time deltas into bounded physics sub-steps (`max_substeps` per frame).
//! - Prevents 2x speed-up when FPS exceeds 30 FPS by tracking fractional sub-step remainder.

#![allow(dead_code)]

use std::sync::OnceLock;

/// Whether dynamic simulation sub-stepping is enabled (`VICTORY_SIM_SUBSTEP=1`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SIM_SUBSTEP").is_some_and(|v| v == "1"))
}

/// Fixed-step / bounded-substep simulation clock decoupled from display refresh rate.
#[derive(Clone, Debug)]
pub struct SimClock {
    fixed_step_s: f64,
    max_frame_dt_s: f64,
    max_substeps: u32,
    accumulator_s: f64,
}

impl SimClock {
    /// Creates a clock targeting `target_hz` (e.g. 60.0 Hz) with spiral-of-death clamping.
    pub fn new(target_hz: f64, max_substeps: u32) -> Self {
        let hz = target_hz.clamp(15.0, 240.0);
        Self {
            fixed_step_s: 1.0 / hz,
            max_frame_dt_s: 0.25,
            max_substeps: max_substeps.clamp(1, 16),
            accumulator_s: 0.0,
        }
    }

    /// Advances real time by `real_dt_s` and returns `(substeps_to_run, step_dt_s, alpha_interp)`.
    pub fn advance(&mut self, real_dt_s: f64) -> (u32, f64, f64) {
        let clamped = if real_dt_s.is_finite() && real_dt_s > 0.0 {
            real_dt_s.min(self.max_frame_dt_s)
        } else {
            0.0
        };
        self.accumulator_s += clamped;
        let mut steps = 0;
        while self.accumulator_s >= self.fixed_step_s && steps < self.max_substeps {
            self.accumulator_s -= self.fixed_step_s;
            steps += 1;
        }
        // Prevent unbounded backlog after multi-second shader stalls.
        if self.accumulator_s > self.fixed_step_s * f64::from(self.max_substeps) {
            self.accumulator_s = 0.0;
        }
        let alpha = (self.accumulator_s / self.fixed_step_s).clamp(0.0, 1.0);
        (steps, self.fixed_step_s, alpha)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_fps_frame_splits_into_multiple_substeps_without_slow_motion() {
        let mut clock = SimClock::new(60.0, 8);
        // 10 FPS frame (100 ms): must produce 6 physics substeps of 1/60 s -> real-time speed preserved
        let (steps, dt, _) = clock.advance(0.100);
        assert_eq!(steps, 6);
        assert!((dt - 1.0 / 60.0).abs() < 1e-6);
    }

    #[test]
    fn high_fps_frame_accumulates_fractional_time_without_speedup() {
        let mut clock = SimClock::new(60.0, 8);
        // 120 FPS (8.333 ms per frame): alternates 0 and 1 step -> exact 60 Hz sim rate
        let (s1, _, _) = clock.advance(1.0 / 120.0);
        let (s2, _, _) = clock.advance(1.0 / 120.0);
        assert_eq!(s1 + s2, 1);
    }
}
