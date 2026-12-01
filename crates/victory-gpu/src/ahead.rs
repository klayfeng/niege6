//! Buffers of 64 KiB made ahead of the title's need for them.
//!
//! Every title buffer gets a copy of the host's, rounded up to 64 KiB, and with
//! `VICTORY_CARD_BUFFERS` a second one in the card's memory. Creating them one by
//! one with `CreateCommittedResource` costs ~0.8 ms per pair on NVIDIA GPUs (2.8 s
//! stall on 3,450 buffers at scene start).
//!
//! By default (`VICTORY_AHEAD_SLAB=1`), this module allocates 16 MiB `ID3D12Heap`
//! slabs (256 x 64 KiB) via `CreateHeap` + `CreatePlacedResource`, replacing
//! thousands of WDDM kernel allocations with a handful of contiguous slabs.
//! Set `VICTORY_AHEAD_SLAB=0` to revert to individual committed buffers for A/B tests.
//!
//! A thread of low priority fills the store while the title shows its logos and
//! keeps some in store afterwards (`VICTORY_BUFFERS_AHEAD=<n>`: that many at first,
//! at most 1024 kept afterwards; default 4096; `0`: disabled).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::{ID3D12Heap, ID3D12Resource};

/// The size of the buffers made ahead: what a title buffer of up to 64 KiB is rounded to.
pub(crate) const SIZE: u64 = 1 << 16;

/// Kept in store once the first lot is made.
const KEPT: usize = 1024;

/// Number of 64 KiB buffers packed into each 16 MiB slab heap.
const SLAB_COUNT: usize = 256;

/// A buffer the CPU maps, and where.
struct Shared(ID3D12Resource, usize);

// SAFETY: D3D12 objects are free-threaded; the address is of the buffer's own mapping, which
// lives as long as it does.
unsafe impl Send for Shared {}

struct Card(ID3D12Resource);

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Card {}

/// Keeps backing slab heaps alive for the lifetime of any placed buffers carved out of them.
struct SlabHeap(#[allow(dead_code)] ID3D12Heap);

// SAFETY: D3D12 heap objects are free-threaded.
unsafe impl Send for SlabHeap {}

static SHARED: Mutex<Vec<Shared>> = Mutex::new(Vec::new());
static CARD: Mutex<Vec<Card>> = Mutex::new(Vec::new());
static SLAB_HEAPS: Mutex<Vec<SlabHeap>> = Mutex::new(Vec::new());
/// Whether the title's buffers get a side in the card's memory (seen by `crate::shadow`).
static CARD_WANTED: AtomicBool = AtomicBool::new(false);
/// Taken from the store: buffers the CPU maps, buffers on the card.
static TAKEN: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

fn first() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_BUFFERS_AHEAD").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(4096).min(16384)
    })
}

fn use_slabs() -> bool {
    static SLAB: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SLAB.get_or_init(|| std::env::var_os("VICTORY_AHEAD_SLAB").is_none_or(|v| v != "0"))
}

/// Starts the thread that makes the buffers, once. Called when the first title buffer of any
/// size gets a copy in the card's memory ([`want_card`]), which is in a run's first second.
pub(crate) fn start() {
    if first() == 0 {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        if std::thread::Builder::new().name("victory-ahead".into()).spawn(fill).is_err() {
            tracing::warn!("no thread for the buffers made ahead: each is made when it is asked for");
        }
    });
}

/// Says that the title's buffers get a side in the card's memory, so such buffers are made
/// ahead from now on.
pub(crate) fn want_card() {
    CARD_WANTED.store(true, Ordering::Relaxed);
    start();
}

/// A buffer of [`SIZE`] the CPU maps, if one is in store.
pub(crate) fn shared() -> Option<(ID3D12Resource, *mut u8)> {
    if first() == 0 {
        return None;
    }
    let made = SHARED.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
    TAKEN[0].fetch_add(1, Ordering::Relaxed);
    Some((made.0, made.1 as *mut u8))
}

/// A buffer of [`SIZE`] in the card's memory, if one is in store. Asking says that the
/// title's buffers get such a side, so they are made ahead from now on.
pub(crate) fn card() -> Option<ID3D12Resource> {
    if first() == 0 {
        return None;
    }
    CARD_WANTED.store(true, Ordering::Relaxed);
    let made = CARD.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
    TAKEN[1].fetch_add(1, Ordering::Relaxed);
    Some(made.0)
}

fn fill() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        // SAFETY: this thread's own priority.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    }
    let mut waited = 0;
    let host = loop {
        if let Some(host) = crate::host::host() {
            break host;
        }
        waited += 1;
        if waited > 1200 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let began = std::time::Instant::now();
    let slabs = use_slabs();
    let mut want = first();
    let mut said = false;
    loop {
        let shared = SHARED.lock().unwrap_or_else(|e| e.into_inner()).len();
        let card = CARD.lock().unwrap_or_else(|e| e.into_inner()).len();
        let card_wanted = CARD_WANTED.load(Ordering::Relaxed);
        let batch_shared = if slabs { (want.saturating_sub(shared)).min(SLAB_COUNT) } else { 1 };
        let batch_card = if slabs { (want.saturating_sub(card)).min(SLAB_COUNT) } else { 1 };
        // On the card only while VRAM is not pressured and has room to spare (<= 70% of guarded budget).
        let card_bytes = SIZE * batch_card.max(1) as u64;
        let card_room = card_wanted
            && !crate::residency::vram_pressured()
            && host.video_memory().is_none_or(|[budget, used, ..]| used + card_bytes <= budget / 100 * 70);
        let (more_shared, more_card) = (shared < want, card < want && card_room);
        if !more_shared && !more_card {
            if !said && shared >= want && (card >= want || !card_room) && card_wanted {
                said = true;
                let slab_heaps = SLAB_HEAPS.lock().unwrap_or_else(|e| e.into_inner()).len();
                tracing::info!(
                    "buffers of 64 KiB made ahead (VICTORY_BUFFERS_AHEAD={}, slab={}, heaps={}): {} the CPU maps, {} on the card, \
                     in store {:.1} s after the first title buffer got its copy on the card; taken meanwhile {} and {}; from now on {} are kept",
                    first(),
                    slabs,
                    slab_heaps,
                    shared,
                    card,
                    began.elapsed().as_secs_f64(),
                    TAKEN[0].load(Ordering::Relaxed),
                    TAKEN[1].load(Ordering::Relaxed),
                    first().min(KEPT)
                );
                want = first().min(KEPT);
            }
            std::thread::sleep(std::time::Duration::from_millis(if said { 20 } else { 50 }));
            continue;
        }
        if more_shared {
            if slabs && batch_shared > 1
                && let Some((heap, buffers)) = host.shared_buffer_slab(batch_shared)
            {
                SLAB_HEAPS.lock().unwrap_or_else(|e| e.into_inner()).push(SlabHeap(heap));
                let mut pool = SHARED.lock().unwrap_or_else(|e| e.into_inner());
                for (buffer, data) in buffers {
                    pool.push(Shared(buffer, data as usize));
                }
            } else if let Some((buffer, data)) = host.shared_buffer_now(SIZE) {
                SHARED.lock().unwrap_or_else(|e| e.into_inner()).push(Shared(buffer, data as usize));
            }
        }
        if more_card {
            if slabs && batch_card > 1
                && let Some((heap, buffers)) = host.uav_buffer_slab(batch_card)
            {
                SLAB_HEAPS.lock().unwrap_or_else(|e| e.into_inner()).push(SlabHeap(heap));
                let mut pool = CARD.lock().unwrap_or_else(|e| e.into_inner());
                for buffer in buffers {
                    pool.push(Card(buffer));
                }
            } else if let Some(buffer) = host.uav_buffer(SIZE) {
                CARD.lock().unwrap_or_else(|e| e.into_inner()).push(Card(buffer));
            }
        }
    }
}
