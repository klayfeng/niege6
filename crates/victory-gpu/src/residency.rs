//! Host-memory admission for speculative texture work and reusable upload storage.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
static PRESSURED: AtomicBool = AtomicBool::new(false);
static VRAM_PRESSURED: AtomicBool = AtomicBool::new(false);
static HEADROOM: AtomicU64 = AtomicU64::new(u64::MAX);

fn memory_status() -> Option<MEMORYSTATUSEX> {
    // SAFETY: the API initializes the fields of a correctly sized structure.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status)
}

// The texture sweep may run for seconds inside a single submitted frame.
static NEXT_COMMIT_SAMPLE: AtomicU64 = AtomicU64::new(0);
static AVAILABLE_COMMIT: AtomicU64 = AtomicU64::new(u64::MAX);
static RETRY_UPLOAD_AT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn allocation_error(error: &windows::core::Error) {
    if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY {
        RETRY_UPLOAD_AT.fetch_max(crate::host::coarse_ms().saturating_add(500), Ordering::Relaxed);
    }
}

thread_local! {
    static STAGING_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn note_staging_deferred() {
    STAGING_DEFERRED.set(true);
}

pub(crate) fn take_staging_deferred() -> bool {
    STAGING_DEFERRED.replace(false)
}

pub(crate) fn upload_refused() -> bool {
    crate::host::coarse_ms() < RETRY_UPLOAD_AT.load(Ordering::Relaxed)
}

fn sample_commit(now: u64) -> u64 {
    let next = NEXT_COMMIT_SAMPLE.load(Ordering::Relaxed);
    if now >= next
        && NEXT_COMMIT_SAMPLE
            .compare_exchange(next, now.saturating_add(32), Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        && let Some(status) = memory_status()
    {
        AVAILABLE_COMMIT.store(status.ullAvailPageFile, Ordering::Relaxed);
    }
    AVAILABLE_COMMIT.load(Ordering::Relaxed)
}

fn has_upload_reserve(commit: u64, bake: bool) -> bool {
    // Keep a protective floor against Rust/game OOM aborts without starving
    // bindless world textures or one-shot ped decoration bakes when steady-state
    // commit headroom sits in the 1-4 GiB range on 32 GiB hosts.
    commit >= if bake { 256 * MIB } else { 512 * MIB }
}

fn has_growth_reserve(commit: u64, bake: bool) -> bool {
    // Growing a fresh 64 MiB upload block for speculative bindless prefetch
    // requires more headroom than reusing slices already committed inside the
    // staging pool.
    commit >= if bake { 256 * MIB } else { 1024 * MIB }
}

/// Leave commit for game allocations and submissions already in flight while
/// still letting bindless textures and one-shot material bakes upload.
pub(crate) fn admit_texture_pass(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    has_upload_reserve(sample_commit(now), bake)
}

/// Whether the staging allocator may commit a brand-new OS upload buffer
/// (reusing existing free ranges in already-committed pool blocks stays open
/// whenever `admit_texture_pass` is true).
pub(crate) fn allow_staging_growth(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    has_growth_reserve(sample_commit(now), bake)
}

/// The budgets of a smaller PC: with 32 GiB of RAM or less, or forced with
/// `VICTORY_RESIDENCY_LIMITED=1` (`=0` forces them off). On a 48 GiB PC with
/// a 12 GB RDNA2 card the driver still lost the device as the world streamed
/// in until these were forced on (Belobug fix loop, iterations 17-18).
pub(crate) fn limited_host_ram() -> bool {
    static LIMITED: OnceLock<bool> = OnceLock::new();
    *LIMITED.get_or_init(|| {
        let forced = std::env::var("VICTORY_RESIDENCY_LIMITED").ok();
        let limited = match forced.as_deref() {
            Some("1") => true,
            Some("0") => false,
            _ => memory_status().is_some_and(|s| s.ullTotalPhys <= 32 * GIB),
        };
        if forced.is_some() {
            tracing::info!(limited, "host-memory budgets of a smaller PC (VICTORY_RESIDENCY_LIMITED)");
        }
        limited
    })
}

fn next_pressure(was: bool, physical: u64, commit: u64) -> bool {
    if was {
        physical < 5 * GIB || commit < 6 * GIB
    } else {
        physical <= 3 * GIB || commit <= 4 * GIB
    }
}

/// Hysteresis for local VRAM pressure and true PCIe shared-memory spill detection.
/// Note: D3D12 upload/staging heaps and file-mapping heaps legitimately reside in
/// shared system memory (1.5-2.5 GiB on 16 GB cards) even when local VRAM is mostly
/// free. Only treat shared memory as a VRAM spill when local VRAM is also elevated,
/// or when shared usage reaches an extreme emergency ceiling.
fn next_vram_pressure(was: bool, local_budget: u64, local_used: u64, shared_used: u64) -> bool {
    if local_budget == 0 {
        return false;
    }
    let high_vram = local_budget >= 11 * GIB;
    if high_vram {
        if was {
            local_used >= local_budget * 80 / 100
                || (local_used >= local_budget * 70 / 100 && shared_used >= 3072 * MIB)
                || shared_used >= 5632 * MIB
        } else {
            local_used >= local_budget * 88 / 100
                || (local_used >= local_budget * 78 / 100 && shared_used >= 4096 * MIB)
                || shared_used >= 7680 * MIB
        }
    } else if was {
        local_used >= local_budget * 74 / 100
            || (local_used >= local_budget * 58 / 100 && shared_used >= 1024 * MIB)
            || shared_used >= 2048 * MIB
    } else {
        local_used >= local_budget * 82 / 100
            || (local_used >= local_budget * 65 / 100 && shared_used >= 1536 * MIB)
            || shared_used >= 3072 * MIB
    }
}

/// Called by the once-per-second submission sweep. A failed sample keeps the last good state.
pub(crate) fn refresh() {
    let Some(status) = memory_status() else { return };
    let (physical, commit) = (status.ullAvailPhys, status.ullAvailPageFile);
    HEADROOM.store(physical.min(commit), Ordering::Relaxed);
    let was = pressured();
    let pressure = next_pressure(was, physical, commit);
    if pressure != was {
        PRESSURED.store(pressure, Ordering::Relaxed);
        if pressure {
            tracing::warn!(
                pid = std::process::id(),
                frame = crate::frame::current(),
                physical_free_mib = physical >> 20,
                available_commit_mib = commit >> 20,
                buffer_mirror_span_mib = crate::shadow::live_span_bytes() >> 20,
                texture_staging_mib = crate::texture::live_staging_bytes() >> 20,
                spare_scratch_mib = crate::host::ALIVE[4].load(Ordering::Relaxed) >> 20,
                game_filled_gpu_texture_mib = crate::resource::KINDS[1].load(Ordering::Relaxed) >> 20,
                "host memory pressure: limiting texture prefetch and idle upload storage"
            );
        } else {
            tracing::info!(physical_free_mib = physical >> 20, available_commit_mib = commit >> 20, "host memory pressure cleared");
        }
    }
    if let Some([local_budget, local_used, _shared_budget, shared_used]) =
        crate::host::host_made().and_then(|h| h.video_memory())
    {
        let was_vram = VRAM_PRESSURED.load(Ordering::Relaxed);
        let now_vram = next_vram_pressure(was_vram, local_budget, local_used, shared_used);
        if now_vram != was_vram {
            VRAM_PRESSURED.store(now_vram, Ordering::Relaxed);
            if now_vram {
                tracing::warn!(
                    frame = crate::frame::current(),
                    local_used_mib = local_used >> 20,
                    local_budget_mib = local_budget >> 20,
                    shared_used_mib = shared_used >> 20,
                    "VRAM pressure or PCIe shared-memory spill detected: throttling speculative texture/buffer work"
                );
            } else {
                tracing::info!(
                    local_used_mib = local_used >> 20,
                    local_budget_mib = local_budget >> 20,
                    shared_used_mib = shared_used >> 20,
                    "VRAM pressure cleared"
                );
            }
        }
    }
}

pub(crate) fn headroom() -> Option<u64> {
    let bytes = HEADROOM.load(Ordering::Relaxed);
    (bytes != u64::MAX).then_some(bytes)
}

pub(crate) fn vram_pressured() -> bool {
    VRAM_PRESSURED.load(Ordering::Relaxed)
}

pub(crate) fn pressured() -> bool {
    PRESSURED.load(Ordering::Relaxed) || VRAM_PRESSURED.load(Ordering::Relaxed)
}

/// True when OS commit headroom is critically low (< 1.5 GiB) or an allocation
/// just failed with `E_OUTOFMEMORY`, requiring emergency throttling.
pub(crate) fn critical_commit() -> bool {
    let now = crate::host::coarse_ms();
    now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) || sample_commit(now) < 1536 * MIB
}

/// A soft per-frame admission limit. A single texture can cross it. The
/// queue retains unserved slots so they can be retried on later frames.
pub(crate) fn prefetch_limit(bytes: u64, pressure: bool, critical: bool, limited: bool, staging: u64) -> u64 {
    if critical {
        bytes.min(16 << 20)
    } else if pressure || (limited && staging >= GIB) {
        bytes.min(64 << 20)
    } else {
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bake_and_lookahead_leave_room_for_live_game_allocations() {
        for (commit, bake, lookahead, growth) in [
            (128 * MIB, false, false, false),
            (256 * MIB, true, false, false),
            (512 * MIB, true, true, false),
            (768 * MIB, true, true, false),
            (1024 * MIB, true, true, true),
        ] {
            assert_eq!(has_upload_reserve(commit, true), bake);
            assert_eq!(has_upload_reserve(commit, false), lookahead);
            assert_eq!(has_growth_reserve(commit, false), growth);
        }
    }

    #[test]
    fn either_constraint_enters_pressure_and_both_must_recover() {
        assert!(next_pressure(false, 12 * GIB, 4 * GIB));
        assert!(next_pressure(false, 3 * GIB, 16 * GIB));
        assert!(next_pressure(true, 4 * GIB, 7 * GIB));
        assert!(next_pressure(true, 6 * GIB, 5 * GIB));
        assert!(!next_pressure(true, 5 * GIB, 6 * GIB));
        assert!(!next_pressure(false, 4 * GIB, 5 * GIB));
    }

    #[test]
    fn prefetch_respects_existing_budgets_and_resumes_after_recovery() {
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB - 1), 512 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, false, 2 * GIB), 512 << 20);
        assert_eq!(prefetch_limit(0, true, true, false, 0), 0);
        assert_eq!(prefetch_limit(8 << 20, true, true, false, 0), 8 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, false, false, 0), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, true, false, 0), 16 << 20);
        assert_eq!(prefetch_limit(192 << 20, false, false, false, 0), 192 << 20);
    }

    #[test]
    fn vram_pressure_tracks_local_ratio_and_shared_spill() {
        let budget_8g = 8 * GIB;
        assert!(!next_vram_pressure(false, budget_8g, 6 * GIB, 512 * MIB));
        // Enters at >= 82% local budget or >= 65% local + >= 1.5 GiB shared spill
        assert!(next_vram_pressure(false, budget_8g, budget_8g * 83 / 100, 256 * MIB));
        assert!(next_vram_pressure(false, budget_8g, budget_8g * 66 / 100, 1536 * MIB));
        // Hysteresis holds until < 74% local and spill clears
        assert!(next_vram_pressure(true, budget_8g, budget_8g * 76 / 100, 256 * MIB));
        assert!(next_vram_pressure(true, budget_8g, budget_8g * 60 / 100, 1024 * MIB));
        assert!(!next_vram_pressure(true, budget_8g, budget_8g * 55 / 100, 512 * MIB));

        // 16 GB card: normal 1.6-3.0 GiB upload/staging shared memory with moderate local VRAM must NOT throttle,
        // and transient initial-load shared spikes must recover once shared usage settles below 5.5 GiB.
        let budget_16g = 14 * GIB;
        assert!(!next_vram_pressure(false, budget_16g, 2 * GIB, 1600 * MIB));
        assert!(!next_vram_pressure(false, budget_16g, budget_16g * 68 / 100, 3500 * MIB));
        assert!(next_vram_pressure(false, budget_16g, budget_16g * 79 / 100, 4200 * MIB));
        assert!(next_vram_pressure(false, budget_16g, budget_16g * 89 / 100, 512 * MIB));
        assert!(next_vram_pressure(false, budget_16g, 9 * GIB, 7800 * MIB));
        // Recovers once local < 70% and shared < 5.5 GiB (or local < 80% and shared < 3 GiB)
        assert!(next_vram_pressure(true, budget_16g, budget_16g * 72 / 100, 3200 * MIB));
        assert!(!next_vram_pressure(true, budget_16g, budget_16g * 68 / 100, 2600 * MIB));
        assert!(!next_vram_pressure(true, budget_16g, budget_16g * 75 / 100, 2500 * MIB));
    }
}
