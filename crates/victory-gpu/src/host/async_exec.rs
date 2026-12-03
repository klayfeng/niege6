//! Multi-queue async compute execution (`VICTORY_ASYNC_QUEUE=1`),
//! submission-overlap write-watch capture (`VICTORY_SUBMIT_OVERLAP=1`),
//! and decoupled / sender-routed swap-chain presentation
//! (`VICTORY_ASYNC_PRESENT=1`, `VICTORY_PRESENT_ON_SEND`).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING, IDXGISwapChain3,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::Interface;

use super::{
    Flight, Host, HostList, LATE_STATS, LINE_MOVED, Late, PRELUDES, RELAY_MOVED, States, Step,
    card_steps, fail, host, late_threads, line, now_us, prelude_pool, publish, record_twin_copy,
    split_send, transition, two_queues, upcheck,
};

/// The card's clock, for the frame line of every run, in microseconds since
/// the last one: how long the card had nothing of ours queued; how much of
/// that while the thread that holds the submission lock was working; and how
/// long that thread stood waiting for the card.
pub(super) static CARD_CLOCK_US: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

static WORKING: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

pub(super) fn working(on: bool) -> bool {
    let now = now_us() + 1;
    let since = WORKING[1].swap(if on { now } else { 0 }, Ordering::Relaxed);
    if since != 0 {
        WORKING[0].fetch_add(now.saturating_sub(since), Ordering::Relaxed);
    }
    since != 0
}

pub(super) fn worked() -> u64 {
    let since = WORKING[1].load(Ordering::Relaxed);
    let now = if since != 0 {
        (now_us() + 1).saturating_sub(since)
    } else {
        0
    };
    WORKING[0].load(Ordering::Relaxed) + now
}

pub(super) fn stood(since: std::time::Instant) {
    CARD_CLOCK_US[2].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
}

pub(super) struct CardClock {
    pub(super) fence: ID3D12Fence,
    pub(super) state: Mutex<(u64, Option<(std::time::Instant, u64)>)>,
    pub(super) sent: Condvar,
}

// SAFETY: a fence (free-threaded) behind a lock.
unsafe impl Send for CardClock {}
// SAFETY: as above.
unsafe impl Sync for CardClock {}

pub(super) fn card_clock_watch(clock: &'static CardClock) {
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        return;
    };
    let mut seen = 0;
    loop {
        let target = {
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            while state.0 == seen {
                state = clock.sent.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            state.0
        };
        // SAFETY: the clock's fence and this thread's event.
        unsafe {
            if clock.fence.SetEventOnCompletion(target, event).is_ok() {
                WaitForSingleObject(event, INFINITE);
            }
        }
        seen = target;
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.0 == target && state.1.is_none() {
            state.1 = Some((std::time::Instant::now(), worked()));
        }
    }
}

pub(super) fn card_clock_line(frames: f64, ms: f64) {
    let [idle, behind, stood] =
        [0, 1, 2].map(|i| CARD_CLOCK_US[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
    tracing::info!(
        "the card's clock per frame: nothing of ours queued {idle:.1} ms (the card about {:.0}% busy by this count), \
         {behind:.1} ms of that while the submitting thread was working (the card idle behind us), the rest while the title \
         had not submitted; the submitting thread stood waiting for the card {stood:.1} ms",
        if ms > 0.0 {
            (100.0 * (1.0 - idle / ms)).clamp(0.0, 100.0)
        } else {
            0.0
        }
    );
}

/// Two-queue generalization of `landable`: each flight carries `(direct_fence,
/// compute_fence)` (0 when that queue did not run for the flight). A flight can
/// land once both queues have completed its respective fence values.
pub(super) fn landable_two(
    line: &[Option<(u64, u64)>],
    direct_done: u64,
    compute_done: u64,
) -> usize {
    line.iter()
        .position(|f| f.is_some_and(|(d, c)| d > direct_done || c > compute_done))
        .unwrap_or(line.len())
}

/// `VICTORY_SUBMIT_OVERLAP=1`: pre-collects write-watch dirty pages into an
/// independent [`crate::watch::WatchSnapshot`] before acquiring `Host::submitted`,
/// overlapping kernel write-watch work with the previous submission's CPU prep.
pub(super) fn submit_overlap() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SUBMIT_OVERLAP").is_some_and(|v| v == "1"))
}

/// `VICTORY_PRESENT_ON_SEND`: routes present copy list + `IDXGISwapChain::Present`
/// through `victory-send` when [`split_send`] is active, avoiding the per-frame
/// `wait_sent()` stall at Present (on by default with `VICTORY_SUBMIT_SPLIT=1`;
/// set `VICTORY_PRESENT_ON_SEND=0` to disable).
pub(super) fn present_on_send() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PRESENT_ON_SEND").is_none_or(|v| v != "0"))
        && split_send()
}

/// Published vs completed count of presents routed through `victory-send`.
static PRESENT_SEND: (Mutex<(u64, u64)>, Condvar) = (Mutex::new((0, 0)), Condvar::new());

pub(super) fn note_present_published() {
    PRESENT_SEND.0.lock().unwrap_or_else(|e| e.into_inner()).0 += 1;
}

pub(super) fn finish_present_on_send(job: AsyncPresentJob) {
    if async_present_on() {
        async_present_submit(job);
    } else {
        run_present_job(job);
    }
    let mut st = PRESENT_SEND.0.lock().unwrap_or_else(|e| e.into_inner());
    st.1 += 1;
    drop(st);
    PRESENT_SEND.1.notify_all();
}

/// Waits until any previous `present_on_send` swap-chain `Present()` call on
/// `victory-send` has finished before touching swap-chain state on the caller.
pub(super) fn wait_present_on_send() {
    let mut st = PRESENT_SEND.0.lock().unwrap_or_else(|e| e.into_inner());
    while st.0 != st.1 {
        st = PRESENT_SEND.1.wait(st).unwrap_or_else(|e| e.into_inner());
    }
}

/// `VICTORY_ASYNC_PRESENT=1`: decouples blocking `IDXGISwapChain::Present`
/// (30-49 ms under DLSS Frame Generation) onto a single persistent OS thread so
/// `queue::behind` immediately prepares & submits frame N+1 in parallel instead
/// of stalling between frames.
pub(super) fn async_present_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_ASYNC_PRESENT").is_ok_and(|v| v.trim() == "1"))
}

pub(super) static ASYNC_PRESENT_TEARING: AtomicBool = AtomicBool::new(true);

pub(super) struct AsyncPresentJob {
    pub(super) swap_chain: IDXGISwapChain3,
    pub(super) texture: ID3D12Resource,
    pub(super) state_u32: u32,
    pub(super) overlay: Option<(ID3D12Resource, u32)>,
    pub(super) size: [u32; 2],
    pub(super) frame: u64,
}

// SAFETY: D3D12 resources and DXGI swap chains are COM pointers handed exclusively to our
// single persistent `"victory-present"` / `"victory-send"` thread while synchronization
// prevents concurrent swap-chain access.
unsafe impl Send for AsyncPresentJob {}

struct AsyncPresentState {
    job: Option<AsyncPresentJob>,
    busy: bool,
}

struct AsyncPresentChannel {
    state: Mutex<AsyncPresentState>,
    wake_worker: Condvar,
    wake_caller: Condvar,
}

pub(super) fn run_present_job(job: AsyncPresentJob) {
    let overlay_ref = job.overlay.as_ref().map(|(o, s)| (o, *s));
    let presenting = crate::streamline::present_begins(
        job.frame,
        crate::streamline::Planes {
            base: (&job.texture, job.state_u32),
            overlay: overlay_ref,
            size: job.size,
        },
    );
    let called = crate::streamline::present_called(&presenting);
    let allow_tearing = ASYNC_PRESENT_TEARING.load(Ordering::Relaxed);
    // SAFETY: exclusive swapchain access on the dedicated present/send thread.
    let shown = unsafe {
        job.swap_chain.Present(
            0,
            if allow_tearing {
                DXGI_PRESENT_ALLOW_TEARING
            } else {
                DXGI_PRESENT(0)
            },
        )
    };
    if shown.is_err() && allow_tearing {
        tracing::warn!(
            error = ?shown,
            "a present shown at once was refused: frames wait for the refresh from here on"
        );
        ASYNC_PRESENT_TEARING.store(false, Ordering::Relaxed);
        // SAFETY: fallback present without tearing flag.
        let _ = unsafe { job.swap_chain.Present(0, DXGI_PRESENT(0)) };
    }
    crate::streamline::present_returned(called);
    crate::streamline::present_ends(presenting);
}

fn async_present_channel() -> &'static AsyncPresentChannel {
    static CH: OnceLock<AsyncPresentChannel> = OnceLock::new();
    static WORKER: OnceLock<()> = OnceLock::new();
    let ch = CH.get_or_init(|| AsyncPresentChannel {
        state: Mutex::new(AsyncPresentState {
            job: None,
            busy: false,
        }),
        wake_worker: Condvar::new(),
        wake_caller: Condvar::new(),
    });
    WORKER.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("victory-present".to_owned())
            .spawn(move || {
                loop {
                    let job = {
                        let mut st = ch.state.lock().unwrap_or_else(|e| e.into_inner());
                        while st.job.is_none() {
                            st = ch
                                .wake_worker
                                .wait(st)
                                .unwrap_or_else(|e| e.into_inner());
                        }
                        st.job.take()
                    };
                    if let Some(job) = job {
                        run_present_job(job);
                        let mut st = ch.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.busy = false;
                        ch.wake_caller.notify_all();
                    }
                }
            });
    });
    ch
}

pub(super) fn async_present_wait_idle() {
    if !async_present_on() {
        return;
    }
    let ch = async_present_channel();
    let mut st = ch.state.lock().unwrap_or_else(|e| e.into_inner());
    while st.busy {
        st = ch
            .wake_caller
            .wait(st)
            .unwrap_or_else(|e| e.into_inner());
    }
}

pub(super) fn async_present_submit(job: AsyncPresentJob) {
    let ch = async_present_channel();
    let mut st = ch.state.lock().unwrap_or_else(|e| e.into_inner());
    while st.busy {
        st = ch
            .wake_caller
            .wait(st)
            .unwrap_or_else(|e| e.into_inner());
    }
    st.busy = true;
    st.job = Some(job);
    ch.wake_worker.notify_one();
}

impl Host {
    /// Lazily initializes the dedicated `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue
    /// and fence when `VICTORY_ASYNC_QUEUE=1`.
    pub(super) fn compute_engine(&self) -> Option<&(ID3D12CommandQueue, ID3D12Fence)> {
        if !two_queues::live() {
            return None;
        }
        self.compute
            .get_or_init(|| {
                // SAFETY: plain D3D12 compute queue + fence creation.
                let made: windows::core::Result<(ID3D12CommandQueue, ID3D12Fence)> = unsafe {
                    (|| {
                        let queue: ID3D12CommandQueue = self.device.CreateCommandQueue(
                            &D3D12_COMMAND_QUEUE_DESC {
                                Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
                                ..Default::default()
                            },
                        )?;
                        let fence: ID3D12Fence =
                            self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
                        Ok((queue, fence))
                    })()
                };
                match made {
                    Ok(pair) => {
                        tracing::info!(
                            "host D3D12 async compute queue ready (VICTORY_ASYNC_QUEUE=1)"
                        );
                        Some(pair)
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "failed to create host async compute queue; falling back to direct queue"
                        );
                        None
                    }
                }
            })
            .as_ref()
    }

    /// Whether a dedicated host compute queue is live and available.
    pub(crate) fn has_compute_queue(&self) -> bool {
        self.compute_engine().is_some()
    }

    /// Highest fence value completed on the async compute queue (`u64::MAX` when unused).
    pub(super) fn compute_completed(&self) -> u64 {
        let Some((_, fence)) = self.compute.get().and_then(|c| c.as_ref()) else {
            return u64::MAX;
        };
        // SAFETY: plain query on a live fence.
        unsafe { fence.GetCompletedValue() }
    }

    /// Counts contiguous Direct (`false`) and Compute (`true`) segments in `engines`.
    pub(super) fn count_engine_segments(engines: &[bool]) -> (u64, u64) {
        let (mut direct, mut compute) = (0u64, 0u64);
        let mut prev: Option<bool> = None;
        for &is_compute in engines {
            if prev != Some(is_compute) {
                if is_compute {
                    compute += 1;
                } else {
                    direct += 1;
                }
                prev = Some(is_compute);
            }
        }
        (direct, compute)
    }

    /// Executes a mixed or pure-Compute list sequence across `self.queue` and
    /// `compute_engine`, inserting GPU-side `Queue::Wait` barriers on every
    /// Direct <-> Compute transition and signalling monotonic fence values
    /// starting at `direct_base` / `compute_base`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_multi_queue(
        &self,
        lists: &[Option<ID3D12CommandList>],
        engines: &[bool],
        direct_base: u64,
        direct_end: u64,
        compute_base: u64,
        mut need_wait_direct: u64,
        mut need_wait_compute: u64,
    ) -> windows::core::Result<()> {
        let (c_queue, c_fence) = self
            .compute_engine()
            .ok_or_else(windows::core::Error::empty)?;
        let (mut cur_d, mut cur_c) = (direct_base, compute_base);
        let mut i = 0usize;
        while i < lists.len() {
            let is_compute = engines.get(i).copied().unwrap_or(false);
            let start = i;
            while i < lists.len() && engines.get(i).copied().unwrap_or(false) == is_compute {
                i += 1;
            }
            // SAFETY: every list in `lists[start..i]` matches `is_compute`'s
            // queue type and is closed; fences belong to `self`.
            unsafe {
                if is_compute {
                    if need_wait_direct > 0 {
                        c_queue.Wait(&self.fence, need_wait_direct)?;
                        need_wait_direct = 0;
                    }
                    c_queue.ExecuteCommandLists(&lists[start..i]);
                    cur_c += 1;
                    c_queue.Signal(c_fence, cur_c)?;
                    need_wait_compute = cur_c;
                } else {
                    if need_wait_compute > 0 {
                        self.queue.Wait(c_fence, need_wait_compute)?;
                        need_wait_compute = 0;
                    }
                    self.queue.ExecuteCommandLists(&lists[start..i]);
                    cur_d += 1;
                    self.queue.Signal(&self.fence, cur_d)?;
                    need_wait_direct = cur_d;
                }
            }
        }
        if direct_end > cur_d {
            // SAFETY: `self.fence` is owned by `self` and `direct_end` was reserved under `submitted`.
            unsafe { self.queue.Signal(&self.fence, direct_end)? };
        }
        Ok(())
    }

    /// Pre-captures write-watch dirty pages into an independent snapshot before
    /// contending on `self.submitted` (`VICTORY_SUBMIT_OVERLAP=1`).
    pub(super) fn pre_capture_snapshot(
        late: bool,
        runs: &[&HostList],
    ) -> Option<crate::watch::WatchSnapshot> {
        if !(late && submit_overlap() && crate::watch::once() && !upcheck::on()) {
            return None;
        }
        let mut pre_ranges = Vec::new();
        for list in runs {
            for step in &list.deferred().copies {
                if let Step::Refresh(shadow, address, len) = step
                    && shadow.asked_ahead()
                {
                    pre_ranges.push((*address, *address + *len));
                }
            }
        }
        (!pre_ranges.is_empty()).then(|| crate::watch::snapshot(&pre_ranges))
    }

    /// Waits for any in-flight async compute fence after the direct fence settles.
    pub(super) fn wait_compute_if_needed(&self) {
        let c_target = self.compute_submitted.load(Ordering::Acquire);
        if c_target > 0
            && let Some((_, c_fence)) = self.compute.get().and_then(|c| c.as_ref())
        {
            // SAFETY: compute fence and event belong to `self` under `submitted`.
            unsafe {
                if c_fence.GetCompletedValue() < c_target
                    && c_fence
                        .SetEventOnCompletion(c_target, self.compute_event)
                        .is_ok()
                {
                    WaitForSingleObject(self.compute_event, INFINITE);
                }
            }
        }
    }

    /// Synchronous multi-queue execution path when `VICTORY_ASYNC_QUEUE=1` runs
    /// compute lists outside `VICTORY_LATE_WAIT`.
    pub(super) fn submit_sync_multi_queue(
        &self,
        submitted: &mut u64,
        lists: &[Option<ID3D12CommandList>],
        engines: &[bool],
        need_cross_wait: bool,
    ) {
        let (n_d, n_c) = Self::count_engine_segments(engines);
        let d_base = *submitted;
        *submitted += n_d;
        let d_end = if n_d > 0 { *submitted } else { 0 };
        let c_base = self.compute_submitted.fetch_add(n_c, Ordering::AcqRel);
        let c_end = if n_c > 0 { c_base + n_c } else { 0 };
        let first_compute = engines.first().copied().unwrap_or(false);
        let wd = if first_compute && need_cross_wait {
            d_base
        } else {
            0
        };
        let wc = if !first_compute && need_cross_wait {
            c_base
        } else {
            0
        };
        let sync_started = std::time::Instant::now();
        if let Err(e) = self.execute_multi_queue(lists, engines, d_base, d_end, c_base, wd, wc) {
            tracing::warn!(error = %e, "multi-queue sync submission failed");
            return;
        }
        self.card_sent();
        // SAFETY: fences and events belong to `self` under `submitted`.
        unsafe {
            working(false);
            if d_end > 0 && self.fence.SetEventOnCompletion(d_end, self.event).is_ok() {
                WaitForSingleObject(self.event, INFINITE);
            }
            if c_end > 0
                && let Some((_, c_fence)) = self.compute.get().and_then(|c| c.as_ref())
                && c_fence
                    .SetEventOnCompletion(c_end, self.compute_event)
                    .is_ok()
            {
                WaitForSingleObject(self.compute_event, INFINITE);
            }
            stood(sync_started);
            working(true);
        }
    }

    /// Sends `list`, a closed list of ours (the present's copy), as a flight
    /// (`late_free_present`). When `present` is `Some` and [`present_on_send`]
    /// is enabled, publishes both the copy list and swap-chain `Present` onto
    /// `victory-send` so the caller never stalls in `wait_sent()`.
    pub(super) fn execute_own(
        &self,
        list: &HostList,
        present: Option<AsyncPresentJob>,
    ) -> (u64, bool) {
        late_threads();
        let route_present = present.is_some() && present_on_send();
        let Some((submitted, sent)) = self.submit(&[list], &[], true, route_present) else {
            return (0, false);
        };
        let number = sent.number;
        {
            let mut line = line();
            let in_place: Vec<(usize, usize)> = sent
                .own
                .iter()
                .flat_map(card_steps::Taken::in_place_written)
                .collect();
            line.joined(&sent.back, &sent.texture_back_ranges, &in_place);
            let super::Line {
                line: items,
                lists: flying,
                target,
                ..
            } = &mut *line;
            *flying += 1;
            if sent.fence > 0 {
                *target = sent.fence;
            }
            items.push(Late::Run(Flight {
                number,
                fence: sent.fence,
                compute_fence: sent.compute_fence,
                lists: Vec::new(),
                order: Vec::new(),
                card: sent.card,
                back: sent.back,
                own: sent.own,
                texture_back_ranges: sent.texture_back_ranges,
            }));
            items.extend(
                sent.writes
                    .into_iter()
                    .map(|(at, what, bytes)| Late::Write(at, what, bytes)),
            );
        }
        let mut routed = false;
        if let Some(mut handoff) = sent.handoff {
            if route_present {
                note_present_published();
                handoff.present = present;
                routed = true;
            }
            publish(handoff);
        }
        LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
        LINE_MOVED.notify_one();
        RELAY_MOVED.notify_one();
        drop(submitted);
        (number, routed)
    }
}

impl HostList {
    /// For Compute lists: depth-twin copies and any texture currently in a
    /// drawing state (`two_queues::NOW`) cannot run on a Compute list; emit a
    /// Direct handoff prelude first to move them to `COMMON (0)`.
    pub(super) fn build_compute_handoff(
        &self,
        syncs: &mut Vec<(Arc<crate::resource::HostTexture>, Arc<crate::resource::Twin>, bool)>,
        uploads: &[(crate::texture::PreludeUpload, bool)],
        states: &States,
    ) -> Option<ID3D12CommandList> {
        const COPY_DEST: u32 = 0x400;
        const COPY_SOURCE: u32 = 0x800;
        let host_state = |state: u32| D3D12_RESOURCE_STATES(state as i32);
        let mut handoff_to_copy = Vec::new();
        let mut handoff_barriers = Vec::new();
        let mut handed: std::collections::HashSet<usize> = std::collections::HashSet::new();
        for (depth, twin, colour) in syncs.iter() {
            let (from, to) = if *colour {
                (depth, &twin.colour)
            } else {
                (&twin.colour, depth)
            };
            for (texture, state) in [(from, COPY_SOURCE), (to, COPY_DEST)] {
                let key = Arc::as_ptr(texture) as usize;
                let real = texture.state.swap(0, Ordering::Relaxed);
                handed.insert(key);
                if real != state {
                    handoff_to_copy.push(transition(
                        &texture.texture,
                        host_state(real),
                        host_state(state),
                    ));
                }
                handoff_barriers.push(transition(
                    &texture.texture,
                    host_state(state),
                    host_state(0),
                ));
            }
        }
        for (upload, _) in uploads {
            let copy = &upload.copy;
            let key = Arc::as_ptr(copy) as usize;
            let real = copy.state.load(Ordering::Relaxed);
            if real & !two_queues::COMPUTE_STATES != 0 && handed.insert(key) {
                copy.state.store(0, Ordering::Relaxed);
                handoff_barriers.push(transition(
                    &copy.texture,
                    host_state(real),
                    host_state(0),
                ));
            }
        }
        for (key, (_, _, copy)) in states.iter() {
            let real = copy.state.load(Ordering::Relaxed);
            if real & !two_queues::COMPUTE_STATES != 0 && handed.insert(*key) {
                copy.state.store(0, Ordering::Relaxed);
                handoff_barriers.push(transition(
                    &copy.texture,
                    host_state(real),
                    host_state(0),
                ));
            }
        }
        if syncs.is_empty() && handoff_barriers.is_empty() {
            return None;
        }
        let mut held = self
            .handoff_prelude
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if held.is_none() {
            let kept = if prelude_pool() {
                PRELUDES.lock().unwrap_or_else(|e| e.into_inner()).pop()
            } else {
                None
            };
            *held = kept.or_else(|| host().and_then(|h| h.make_prelude_kind(false)));
        }
        let Some((allocator, list)) = held.as_ref() else {
            fail(format_args!(
                "no direct host list for a compute handoff prelude"
            ));
        };
        // SAFETY: the handoff prelude is not executing; resources are live.
        let recorded = unsafe {
            allocator.Reset().and_then(|()| {
                list.Reset(allocator, None)?;
                if !handoff_to_copy.is_empty() {
                    list.ResourceBarrier(&handoff_to_copy);
                }
                for (depth, twin, colour) in syncs.iter() {
                    record_twin_copy(list, &depth.texture, twin, *colour);
                }
                if !handoff_barriers.is_empty() {
                    list.ResourceBarrier(&handoff_barriers);
                }
                list.Close()
            })
        };
        if let Err(e) = recorded {
            fail(format_args!("a compute handoff prelude did not record ({e})"));
        }
        syncs.clear();
        list.cast().ok()
    }
}
