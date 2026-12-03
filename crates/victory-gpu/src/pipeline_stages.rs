//! Lock-free five-stage frame pipeline telemetry aggregator.
//!
//! Tracks real per-stage execution time (microseconds), sample counts, and peak
//! latency across the five active submission pipeline stages:
//! 1. [`Stage::Thin`]    — background translation of recorded thin command lists (`list/thin.rs`)
//! 2. [`Stage::Submit`]  — CPU submission preparation, write-watch & buffer refreshes (`host.rs::submit`)
//! 3. [`Stage::Send`]    — D3D12 `ExecuteCommandLists` + `Signal` dispatch (`host.rs::send_published`)
//! 4. [`Stage::Relay`]   — asynchronous post-GPU landing & read-back merge (`host.rs::relay_land`)
//! 5. [`Stage::Present`] — swap-chain blit & `IDXGISwapChain::Present` (`host.rs::present_planes`)
//!
//! Controlled by `VICTORY_STAGE_PIPELINE` (enabled by default; set `"0"` to silence).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Total number of tracked submission pipeline stages.
pub const STAGE_COUNT: usize = 5;

/// Human-readable labels matching [`Stage`] discriminants.
pub const STAGE_NAMES: [&str; STAGE_COUNT] = ["thin", "submit", "send", "relay", "present"];

/// Whether five-stage pipeline telemetry collection & periodic logging are
/// enabled (`VICTORY_STAGE_PIPELINE`, on by default unless set to `"0"`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_STAGE_PIPELINE").is_none_or(|v| v != "0"))
}

/// Real execution stages of the Niege6 submission pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Stage {
    Thin = 0,
    Submit = 1,
    Send = 2,
    Relay = 3,
    Present = 4,
}

impl Stage {
    /// All stages in pipeline order.
    pub const ALL: [Stage; STAGE_COUNT] = [
        Stage::Thin,
        Stage::Submit,
        Stage::Send,
        Stage::Relay,
        Stage::Present,
    ];

    /// Short stage identifier used in periodic frame logs.
    pub const fn name(self) -> &'static str {
        STAGE_NAMES[self as usize]
    }
}

/// Point-in-time snapshot of [`PipelineStageStats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageSnapshot {
    pub total_us: [u64; STAGE_COUNT],
    pub samples: [u64; STAGE_COUNT],
    pub max_us: [u64; STAGE_COUNT],
}

impl StageSnapshot {
    /// Returns `true` if at least one stage recorded a sample in this window.
    pub fn any(&self) -> bool {
        self.samples.iter().any(|&n| n > 0)
    }

    /// Mean duration in microseconds for `stage` (0 if no samples).
    pub fn avg_us(&self, stage: Stage) -> u64 {
        let i = stage as usize;
        let n = self.samples[i];
        if n == 0 { 0 } else { self.total_us[i] / n }
    }

    /// Accumulated time for `stage` normalized to milliseconds per frame.
    pub fn per_frame_ms(&self, stage: Stage, frames: f64) -> f64 {
        if frames <= 0.0 {
            return 0.0;
        }
        self.total_us[stage as usize] as f64 / (frames * 1e3)
    }

    /// Formats a single compact summary line for the periodic frame log, or
    /// `None` if no samples were recorded.
    pub fn format_summary(&self, frames: f64) -> Option<String> {
        if !self.any() {
            return None;
        }
        let mut parts = Vec::with_capacity(STAGE_COUNT);
        for stage in Stage::ALL {
            let i = stage as usize;
            let n = self.samples[i];
            if n == 0 {
                parts.push(format!("{} 0", stage.name()));
            } else {
                parts.push(format!(
                    "{} {:.2} ms/f ({}x, avg {} us, max {} us)",
                    stage.name(),
                    self.per_frame_ms(stage, frames),
                    n,
                    self.avg_us(stage),
                    self.max_us[i],
                ));
            }
        }
        Some(format!("pipeline stages: {}", parts.join(" | ")))
    }
}

/// Lock-free atomic metrics aggregator for all five pipeline stages.
pub struct PipelineStageStats {
    total_us: [AtomicU64; STAGE_COUNT],
    samples: [AtomicU64; STAGE_COUNT],
    max_us: [AtomicU64; STAGE_COUNT],
}

impl Default for PipelineStageStats {
    fn default() -> Self {
        Self::new()
    }
}

impl PipelineStageStats {
    /// Creates a zero-initialized lock-free aggregator.
    pub const fn new() -> Self {
        Self {
            total_us: [const { AtomicU64::new(0) }; STAGE_COUNT],
            samples: [const { AtomicU64::new(0) }; STAGE_COUNT],
            max_us: [const { AtomicU64::new(0) }; STAGE_COUNT],
        }
    }

    /// Records a single stage duration in microseconds using lock-free relaxed atomics.
    #[inline]
    pub fn record(&self, stage: Stage, us: u64) {
        let i = stage as usize;
        self.total_us[i].fetch_add(us, Ordering::Relaxed);
        self.samples[i].fetch_add(1, Ordering::Relaxed);
        self.max_us[i].fetch_max(us, Ordering::Relaxed);
    }

    /// Mean duration in microseconds for `stage` since the last reset.
    pub fn avg_us(&self, stage: Stage) -> u64 {
        let i = stage as usize;
        let n = self.samples[i].load(Ordering::Relaxed);
        if n == 0 { 0 } else { self.total_us[i].load(Ordering::Relaxed) / n }
    }

    /// Non-destructively reads the current counters.
    pub fn peek(&self) -> StageSnapshot {
        StageSnapshot {
            total_us: std::array::from_fn(|i| self.total_us[i].load(Ordering::Relaxed)),
            samples: std::array::from_fn(|i| self.samples[i].load(Ordering::Relaxed)),
            max_us: std::array::from_fn(|i| self.max_us[i].load(Ordering::Relaxed)),
        }
    }

    /// Atomically swaps all counters back to zero and returns the captured window.
    pub fn snapshot_and_reset(&self) -> StageSnapshot {
        StageSnapshot {
            total_us: std::array::from_fn(|i| self.total_us[i].swap(0, Ordering::Relaxed)),
            samples: std::array::from_fn(|i| self.samples[i].swap(0, Ordering::Relaxed)),
            max_us: std::array::from_fn(|i| self.max_us[i].swap(0, Ordering::Relaxed)),
        }
    }
}

static GLOBAL: PipelineStageStats = PipelineStageStats::new();

/// Returns the process-wide lock-free stage telemetry aggregator.
pub fn global() -> &'static PipelineStageStats {
    &GLOBAL
}

/// Records `us` microseconds for `stage` in the global aggregator when enabled.
#[inline]
pub fn record(stage: Stage, us: u64) {
    if enabled() {
        GLOBAL.record(stage, us);
    }
}

/// Captures and resets the global stage metrics window.
pub fn take_snapshot() -> StageSnapshot {
    GLOBAL.snapshot_and_reset()
}

/// Emits the periodic five-stage summary line into the frame log and resets the window.
pub fn log_line(frames: f64) {
    if !enabled() {
        return;
    }
    let snap = GLOBAL.snapshot_and_reset();
    if let Some(line) = snap.format_summary(frames) {
        tracing::info!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_record_avg_max_and_reset() {
        let stats = PipelineStageStats::new();
        assert!(!stats.peek().any());
        stats.record(Stage::Thin, 200);
        stats.record(Stage::Thin, 600);
        stats.record(Stage::Submit, 1500);
        stats.record(Stage::Send, 300);
        stats.record(Stage::Relay, 450);
        stats.record(Stage::Present, 100);

        assert_eq!(stats.avg_us(Stage::Thin), 400);
        assert_eq!(stats.avg_us(Stage::Submit), 1500);
        let peeked = stats.peek();
        assert!(peeked.any());
        assert_eq!(peeked.samples, [2, 1, 1, 1, 1]);
        assert_eq!(peeked.max_us, [600, 1500, 300, 450, 100]);

        let taken = stats.snapshot_and_reset();
        assert_eq!(taken, peeked);
        assert!(!stats.peek().any());
        assert_eq!(stats.avg_us(Stage::Thin), 0);

        let line = taken.format_summary(10.0).expect("non-empty summary");
        for label in STAGE_NAMES {
            assert!(line.contains(label), "summary missing stage {label}: {line}");
        }
        assert!(stats.peek().format_summary(10.0).is_none());
    }

    #[test]
    fn stats_concurrent_lock_free_updates_are_exact() {
        let stats = PipelineStageStats::new();
        std::thread::scope(|s| {
            for stage in Stage::ALL {
                s.spawn(|| {
                    for i in 1..=200u64 {
                        stats.record(stage, i);
                    }
                });
            }
        });
        let snap = stats.snapshot_and_reset();
        for stage in Stage::ALL {
            let idx = stage as usize;
            assert_eq!(snap.samples[idx], 200);
            assert_eq!(snap.total_us[idx], 200 * 201 / 2);
            assert_eq!(snap.max_us[idx], 200);
        }
    }
}
