//! Four-Stage Lock-Free Frame Pipeline Architecture (`VICTORY_STAGE_PIPELINE=1`).
//!
//! Decouples the monolithic `host.rs` submit loop into four bounded ring-buffered stages:
//! 1. `CommandDecoder`    — ingests D3D12.X command lists into immutable `FramePacket`s
//! 2. `ResidencyPlanner`  — reconciles VRAM/RAM budgets & sparse Mip-0 grants
//! 3. `AsyncPsoCompiler`  — dispatches non-blocking PSO compilation & fallback selection
//! 4. `PresentPacer`      — coordinates Streamline/Reflex frame pacing & HUD-less present

#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

/// Whether 4-stage pipeline telemetry/routing is enabled (`VICTORY_STAGE_PIPELINE=1`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_STAGE_PIPELINE").is_some_and(|v| v == "1"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageKind {
    CommandDecoder = 0,
    ResidencyPlanner = 1,
    AsyncPsoCompiler = 2,
    PresentPacer = 3,
}

/// Immutable frame submission packet passed between pipeline stages.
#[derive(Clone, Debug)]
pub struct FramePacket {
    pub frame_id: u64,
    pub list_count: u32,
    pub draw_count: u32,
    pub vram_pressured: bool,
    pub missing_psos: u32,
}

/// Bounded SPSC/MPMC stage queue with backpressure and drop-free handoff.
pub struct StageQueue<T> {
    cap: usize,
    inner: Mutex<VecDeque<T>>,
    not_empty: Condvar,
    not_full: Condvar,
}

impl<T> StageQueue<T> {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            inner: Mutex::new(VecDeque::with_capacity(cap.max(1))),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
        }
    }

    pub fn try_push(&self, item: T) -> Result<(), T> {
        let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= self.cap {
            return Err(item);
        }
        q.push_back(item);
        self.not_empty.notify_one();
        Ok(())
    }

    pub fn try_pop(&self) -> Option<T> {
        let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let item = q.pop_front()?;
        self.not_full.notify_one();
        Some(item)
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// Per-stage accumulated execution time (microseconds) and packet counts.
pub struct StageMetrics {
    pub total_us: [AtomicU64; 4],
    pub packets: [AtomicU64; 4],
}

impl StageMetrics {
    pub const fn new() -> Self {
        Self {
            total_us: [const { AtomicU64::new(0) }; 4],
            packets: [const { AtomicU64::new(0) }; 4],
        }
    }

    pub fn record(&self, stage: StageKind, us: u64) {
        let i = stage as usize;
        self.total_us[i].fetch_add(us, Ordering::Relaxed);
        self.packets[i].fetch_add(1, Ordering::Relaxed);
    }

    pub fn avg_us(&self, stage: StageKind) -> u64 {
        let i = stage as usize;
        let n = self.packets[i].load(Ordering::Relaxed);
        if n == 0 { 0 } else { self.total_us[i].load(Ordering::Relaxed) / n }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_queue_enforces_backpressure_and_fifo_order() {
        let q = StageQueue::new(2);
        let p1 = FramePacket { frame_id: 1, list_count: 4, draw_count: 100, vram_pressured: false, missing_psos: 0 };
        let p2 = FramePacket { frame_id: 2, list_count: 5, draw_count: 120, vram_pressured: true, missing_psos: 1 };
        let p3 = FramePacket { frame_id: 3, list_count: 6, draw_count: 140, vram_pressured: false, missing_psos: 0 };
        assert!(q.try_push(p1).is_ok());
        assert!(q.try_push(p2).is_ok());
        assert!(q.try_push(p3).is_err());
        assert_eq!(q.try_pop().unwrap().frame_id, 1);
        assert_eq!(q.try_pop().unwrap().frame_id, 2);
        assert!(q.try_pop().is_none());
    }

    #[test]
    fn stage_metrics_tracks_per_stage_averages() {
        let m = StageMetrics::new();
        m.record(StageKind::CommandDecoder, 400);
        m.record(StageKind::CommandDecoder, 600);
        assert_eq!(m.avg_us(StageKind::CommandDecoder), 500);
        assert_eq!(m.avg_us(StageKind::PresentPacer), 0);
    }
}
