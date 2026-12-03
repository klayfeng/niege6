//! `victory warm`: host pipelines made ahead of a run (`known_pipelines`), in
//! processes of their own: a compiler that crashes or hangs costs one pipeline.
//!
//! Also hosts:
//! - `--worker`: persistent stdin/stdout compilation loop used by runtime
//!   `VICTORY_ISOLATED_PSO=1` worker pools.
//! - `--library-only` (and the default end-of-warm library pass, controlled by
//!   `--build-library`, `--no-library`, and `VICTORY_WARM_LIBRARY=0`): a
//!   single-process sequential pass over validated `early-pipelines.txt`
//!   pipelines that serializes `host-pipelines.bin`.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use victory_hle::known_pipelines as known;

/// Pipelines a process makes before another takes its place: the compiler's
/// and the translations' memory goes with it.
const AT_ONCE: usize = 40;
/// A pipeline that takes longer is taken for one the compiler hangs on.
const LONGEST: Duration = Duration::from_secs(180);

/// As the runs count one that takes long.
const SLOW_MS: f64 = 1000.0;

const SHADERS_FILE: &str = "known-shaders.bin";
const PIPELINES_FILE: &str = "known-pipelines.bin";
const QUARANTINE_FILE: &str = "quarantined_pipelines.txt";
/// Compute stage index in `known-shaders.bin` / `known-pipelines.bin`.
const COMPUTE_STAGE: u8 = 5;

/// Name length and 64-bit FNV-1a hash (matching `victory-gpu/src/pipeline/make.rs`
/// and `ambient.rs` without storing any title names in the repository).
#[derive(Clone, Copy)]
struct Name {
    len: usize,
    fnv: u64,
}

const RT_RESOLVE: Name = Name {
    len: 20,
    fnv: 0x6854_1240_ea05_c84a,
};
const ACTIVATE_RAYS: Name = Name {
    len: 28,
    fnv: 0x4a10_5f92_c2a3_8ecc,
};

pub struct Options {
    pub jobs: Option<usize>,
    pub limit: Option<usize>,
    pub again: bool,
    pub used: bool,
    pub build_library: bool,
    pub no_library: bool,
    pub worker: bool,
    pub these: Option<String>,
    pub library_only: bool,
}

fn folder() -> Result<PathBuf> {
    let cfg = victory_core::Config::load()?;
    Ok(cfg.cache_subdir("shaders")?.with_file_name("pipelines"))
}

pub fn run(opts: Options) -> Result<()> {
    let dir = folder()?;
    if opts.worker {
        return worker_loop(&dir);
    }
    if opts.library_only {
        return build_library_in_process(&dir);
    }
    if let Some(these) = opts.these {
        return make(&dir, &these);
    }
    let began = Instant::now();
    victory_hle::known_pipelines::use_translations(dir.with_file_name("shaders"));
    let fingerprint = known::fingerprint();
    let done_file = dir.join("warm-done.txt");
    let bad_file = dir.join("warm-bad.txt");
    let quarantine_file = dir.join(QUARANTINE_FILE);
    let keys = known::keys(&dir);
    let listed = std::fs::read_to_string(&done_file).unwrap_or_default();
    let mut done: HashSet<&str> = HashSet::new();
    for line in listed.lines() {
        if let Some((of, key)) = line.split_once(' ')
            && of == fingerprint
        {
            done.insert(key.trim());
        }
    }
    let mut bad = parse_bad_keys(&std::fs::read_to_string(&bad_file).unwrap_or_default());
    bad.extend(parse_bad_keys(
        &std::fs::read_to_string(&quarantine_file).unwrap_or_default(),
    ));
    let left_out = left_out_indices(&dir);
    let early = std::fs::read_to_string(dir.join("early-pipelines.txt")).unwrap_or_default();
    let early: HashSet<&str> = early
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    // Those earlier runs drew with first, the others in no order (by key).
    let mut all: Vec<usize> = (0..keys.len())
        .filter(|&n| {
            let key = keys[n].as_str();
            (opts.again || !done.contains(key))
                && !bad.contains(key)
                && !left_out.contains(&n)
                && (!opts.used || early.contains(key))
        })
        .collect();
    all.sort_by_key(|&n| (!early.contains(keys[n].as_str()), &keys[n]));
    all.truncate(opts.limit.unwrap_or(usize::MAX));
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let jobs = opts.jobs.unwrap_or(cores * 2 / 3).max(1);
    println!(
        "{} pipelines known, {} made before ({fingerprint}), {} bad, {} left out; {} to make, {jobs} processes",
        keys.len(),
        done.len(),
        bad.len(),
        left_out.len(),
        all.len()
    );
    let chunks: Vec<&[usize]> = all.chunks(AT_ONCE).collect();
    let next = AtomicUsize::new(0);
    let state = Mutex::new((Vec::<f64>::new(), 0usize, 0usize));
    let done_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&done_file)?,
    );
    // (Read back by the runs: these are made beside the others, not before.)
    let slow_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("slow-pipelines.txt"))?,
    );
    let bad_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&bad_file)?,
    );
    std::thread::scope(|s| {
        for _ in 0..jobs.min(chunks.len()) {
            s.spawn(|| {
                while let Some(&chunk) = chunks.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let mut rest = chunk;
                    while !rest.is_empty() {
                        let (made, ended) = child(rest, |n, ms, there| {
                            if ms >= SLOW_MS {
                                let _ = writeln!(lock(&slow_out), "\n{} {ms:.0}", keys[n]);
                            }
                            let mut state = lock(&state);
                            state.0.push(ms);
                            state.1 += usize::from(!there);
                            let count = state.0.len();
                            if count.is_multiple_of(1000) {
                                println!(
                                    "{count} of {}, {:.0} s",
                                    all.len(),
                                    began.elapsed().as_secs_f64()
                                );
                            }
                            drop(state);
                            let _ = writeln!(lock(&done_out), "{fingerprint} {}", keys[n]);
                        });
                        rest = &rest[made.min(rest.len())..];
                        match (ended, rest.split_first()) {
                            (Some(why), Some((&n, after))) => {
                                // The one it was at.
                                println!("pipeline {n} {}: {why}", keys[n]);
                                let _ = writeln!(lock(&bad_out), "{} {why}", keys[n]);
                                lock(&state).2 += 1;
                                rest = after;
                            }
                            _ => break,
                        }
                    }
                }
            });
        }
    });
    // Flush and close append handles before the library-serialization pass reads them.
    drop(done_out);
    drop(slow_out);
    drop(bad_out);

    let (mut times, refused, crashed) = state.into_inner().unwrap_or_else(|e| e.into_inner());
    times.sort_by(f64::total_cmp);
    let at = |q: f64| {
        times
            .get((times.len() as f64 * q) as usize)
            .copied()
            .unwrap_or(0.0)
    };
    println!(
        "{} made in {:.0} s ({refused} have no host pipeline, {crashed} ended their process); ms each: median {:.1}, p90 {:.1}, p99 {:.1}, most {:.0}, sum {:.0} s",
        times.len(),
        began.elapsed().as_secs_f64(),
        at(0.5),
        at(0.9),
        at(0.99),
        times.last().copied().unwrap_or(0.0),
        times.iter().sum::<f64>() / 1e3
    );

    if should_build_library(opts.build_library, opts.no_library) {
        spawn_library_builder(&fingerprint);
    }
    Ok(())
}

fn should_build_library(build_library: bool, no_library: bool) -> bool {
    let env_val = std::env::var("VICTORY_WARM_LIBRARY").ok();
    should_build_library_from(build_library, no_library, env_val.as_deref())
}

fn should_build_library_from(
    build_library: bool,
    no_library: bool,
    env_val: Option<&str>,
) -> bool {
    if no_library {
        return false;
    }
    if build_library {
        return true;
    }
    env_val.is_none_or(|v| v.trim() != "0")
}

/// Runs the single-process sequential `host-pipelines.bin` serialization pass in a fresh
/// child process so static samplers discovered during warming are primed from the start.
fn spawn_library_builder(warm_fingerprint: &str) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let status = Command::new(exe)
        .args(["warm", "--library-only"])
        .env("VICTORY_ISOLATED_PSO", "0")
        .env("VICTORY_WARM_FINGERPRINT", warm_fingerprint)
        .stdin(Stdio::null())
        .status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => println!("library: host-pipelines.bin builder exited with {s}"),
        Err(e) => println!("library: could not start host-pipelines.bin builder: {e}"),
    }
}

/// Single-process sequential pass: opens `library::use_pipeline_cache()` (via
/// `d3d12x::use_shader_cache`), compiles/loads the validated `early-pipelines.txt`
/// pipelines in deterministic order, and persists `host-pipelines.bin`.
fn build_library_in_process(dir: &Path) -> Result<()> {
    let began = Instant::now();
    let cfg = victory_core::Config::load()?;
    // Opens both `library::use_pipeline_cache(pipelines)` and `shader_cache::use_shader_cache(shaders)`
    // and sets the static-sampler folder before the D3D12 device is created.
    victory_hle::modules::d3d12x::use_shader_cache(cfg.cache_subdir("shaders")?);
    let fingerprint = known::fingerprint();
    let parent_fp = std::env::var("VICTORY_WARM_FINGERPRINT").ok();
    let keys = known::keys(dir);
    let early_text = std::fs::read_to_string(dir.join("early-pipelines.txt")).unwrap_or_default();
    let early: HashSet<String> = early_text
        .lines()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty())
        .collect();
    if early.is_empty() {
        println!("library: no early-pipelines.txt entries to serialize into host-pipelines.bin");
        std::process::exit(0);
    }
    let done_text = std::fs::read_to_string(dir.join("warm-done.txt")).unwrap_or_default();
    let mut done: HashSet<String> = HashSet::new();
    for line in done_text.lines() {
        if let Some((of, key)) = line.split_once(' ')
            && (of == fingerprint || parent_fp.as_deref() == Some(of))
        {
            let k = key.trim().to_ascii_lowercase();
            if !k.is_empty() {
                done.insert(k);
            }
        }
    }
    let mut bad = parse_bad_keys(&std::fs::read_to_string(dir.join("warm-bad.txt")).unwrap_or_default());
    bad.extend(parse_bad_keys(
        &std::fs::read_to_string(dir.join(QUARANTINE_FILE)).unwrap_or_default(),
    ));
    let left_out = left_out_indices(dir);

    let mut which: Vec<usize> = (0..keys.len())
        .filter(|&n| {
            let key = keys[n].as_str();
            early.contains(key) && done.contains(key) && !bad.contains(key) && !left_out.contains(&n)
        })
        .collect();
    which.sort_by(|&a, &b| keys[a].cmp(&keys[b]));

    if which.is_empty() {
        println!(
            "library: 0 validated early pipelines ({} listed in early-pipelines.txt) for fingerprint {fingerprint}",
            early.len()
        );
        std::process::exit(0);
    }

    println!(
        "library: serializing {} validated early pipelines into host-pipelines.bin (sequential)...",
        which.len()
    );
    let mut built = 0usize;
    let mut refused = 0usize;
    known::make(dir, &which, |_, came| {
        if let Some((_, there)) = came {
            if there {
                built += 1;
            } else {
                refused += 1;
            }
        }
    });
    victory_hle::modules::dstorage::save_pipeline_cache();
    println!(
        "library: {built} early pipelines stored into host-pipelines.bin ({refused} refused) in {:.1} s",
        began.elapsed().as_secs_f64()
    );
    let _ = std::io::stdout().flush();
    std::process::exit(0)
}

/// Persistent stdin/stdout isolated PSO compilation worker (`victory warm --worker`).
///
/// Protocol (one request per line on stdin, one response per line on stdout):
/// - Startup: prints `READY` once the D3D12 device and static samplers are primed.
/// - `P <key> <hex-payload>` -> decodes inline pipeline payload and compiles via `HostPipeline::new`.
///   Replies `OK <key> <ms> <0|1>` or `ERR <key> <reason>`.
/// - `K <key>` or `<key>` -> looks up `<key>` in `known-pipelines.bin` and compiles via `known::make`.
///   Replies `OK <key> <ms> <0|1>` or `MISS <key>`.
/// - `QUIT` -> flushes stdout and exits cleanly.
fn worker_loop(dir: &Path) -> Result<()> {
    let cfg = victory_core::Config::load()?;
    // Driver cache only (do not open `host-pipelines.bin` from worker children).
    known::use_translations(cfg.cache_subdir("shaders")?);
    // Eagerly initialize the D3D12 device and prime static samplers before advertising `READY`.
    let _ = known::fingerprint();

    let mut key_index: Option<HashMap<String, usize>> = None;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    writeln!(out, "READY")?;
    out.flush()?;

    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "QUIT" {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("P ") {
            let Some((key, hex)) = rest.split_once(' ') else {
                writeln!(out, "ERR unknown malformed_request")?;
                out.flush()?;
                continue;
            };
            let key = key.trim();
            let Some(payload) = decode_hex(hex.trim()) else {
                writeln!(out, "ERR {key} invalid_hex")?;
                out.flush()?;
                continue;
            };
            let began = Instant::now();
            let resp = match victory_hle::modules::dstorage::compile_worker_payload(&payload) {
                Ok(made) => format!(
                    "OK {key} {:.2} {}",
                    began.elapsed().as_secs_f64() * 1e3,
                    u8::from(made)
                ),
                Err(why) => format!("ERR {key} {why}"),
            };
            if writeln!(out, "{resp}").and_then(|()| out.flush()).is_err() {
                std::process::exit(1);
            }
            continue;
        }
        let key = trimmed
            .strip_prefix("K ")
            .unwrap_or(trimmed)
            .trim()
            .to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        let idx = lookup_known_key(dir, &mut key_index, &key);
        let resp = match idx {
            Some(idx) => {
                let mut outcome = (0.0f64, false);
                known::make(dir, &[idx], |_, came| {
                    if let Some(res) = came {
                        outcome = res;
                    }
                });
                format!("OK {key} {:.2} {}", outcome.0, u8::from(outcome.1))
            }
            None => format!("MISS {key}"),
        };
        if writeln!(out, "{resp}").and_then(|()| out.flush()).is_err() {
            std::process::exit(1);
        }
    }
    let _ = out.flush();
    std::process::exit(0)
}

fn lookup_known_key(
    dir: &Path,
    cache: &mut Option<HashMap<String, usize>>,
    key: &str,
) -> Option<usize> {
    if let Some(map) = cache.as_ref()
        && let Some(&idx) = map.get(key)
    {
        return Some(idx);
    }
    let fresh: HashMap<String, usize> = known::keys(dir)
        .into_iter()
        .enumerate()
        .map(|(i, k)| (k.to_ascii_lowercase(), i))
        .collect();
    let found = fresh.get(key).copied();
    *cache = Some(fresh);
    found
}

fn parse_bad_keys(text: &str) -> HashSet<String> {
    text.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return None;
            }
            trimmed
                .split_whitespace()
                .next()
                .filter(|k| !k.is_empty())
                .map(str::to_ascii_lowercase)
        })
        .collect()
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    let raw = hex.as_bytes();
    if !raw.len().is_multiple_of(2) {
        return None;
    }
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = Vec::with_capacity(raw.len() / 2);
    for pair in raw.chunks_exact(2) {
        out.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
    }
    Some(out)
}

const fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    let mut i = 0;
    while i < bytes.len() {
        h = (h ^ bytes[i] as u64).wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    h
}

fn holds_name(container: &[u8], name: Name) -> bool {
    memchr::memmem::find_iter(container, b"CS_")
        .any(|at| container.get(at..at + name.len).is_some_and(|w| fnv1a(w) == name.fnv))
}

fn shader_short_hash(hash: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(16);
    for &b in &hash[..8] {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Identifies indices in `known-pipelines.bin` that runtime `make::left_out` would skip
/// (e.g., `RT_RESOLVE` without BVH, `ACTIVATE_RAYS` when `VICTORY_ACTIVATE_RAYS=0`, or
/// shaders named in `VICTORY_LEAVE_OUT`).
fn left_out_indices(dir: &Path) -> HashSet<usize> {
    let leave_out: HashSet<String> = std::env::var("VICTORY_LEAVE_OUT")
        .unwrap_or_default()
        .split(',')
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect();
    let bvh_builder = std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1");
    let skip_rt = !bvh_builder && std::env::var_os("VICTORY_RT_RESOLVE").is_none_or(|v| v == "0");
    let skip_activate = std::env::var_os("VICTORY_ACTIVATE_RAYS").is_some_and(|v| v == "0");
    left_out_indices_with(dir, &leave_out, skip_rt, skip_activate, RT_RESOLVE, ACTIVATE_RAYS)
}

fn left_out_indices_with(
    dir: &Path,
    leave_out: &HashSet<String>,
    skip_rt: bool,
    skip_activate: bool,
    rt_resolve: Name,
    activate_rays: Name,
) -> HashSet<usize> {
    if leave_out.is_empty() && !skip_rt && !skip_activate {
        return HashSet::new();
    }
    let Ok(file) = std::fs::File::open(dir.join(SHADERS_FILE)) else {
        return HashSet::new();
    };
    let len = file.metadata().map_or(0, |m| m.len());
    let mut reader = BufReader::new(file);
    let mut at = 0u64;
    let mut head = [0u8; 37];
    let mut buf = Vec::new();
    let mut skipped_shaders: HashSet<[u8; 32]> = HashSet::new();
    while reader.read_exact(&mut head).is_ok() {
        let stage = head[0];
        let size = u32::from_le_bytes([head[33], head[34], head[35], head[36]]);
        if at + 37 + u64::from(size) > len {
            break;
        }
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&head[1..33]);
        let by_hash = !leave_out.is_empty() && leave_out.contains(&shader_short_hash(&hash));
        let need_scan = !by_hash && stage == COMPUTE_STAGE && (skip_rt || skip_activate);
        if need_scan {
            buf.resize(size as usize, 0);
            if reader.read_exact(&mut buf).is_err() {
                break;
            }
            if (skip_rt && holds_name(&buf, rt_resolve))
                || (skip_activate && holds_name(&buf, activate_rays))
            {
                skipped_shaders.insert(hash);
            }
        } else {
            if by_hash {
                skipped_shaders.insert(hash);
            }
            if reader.seek_relative(i64::from(size)).is_err() {
                break;
            }
        }
        at += 37 + u64::from(size);
    }
    if skipped_shaders.is_empty() {
        return HashSet::new();
    }
    let bytes = std::fs::read(dir.join(PIPELINES_FILE)).unwrap_or_default();
    let mut skipped_pipelines = HashSet::new();
    let (mut pos, mut idx) = (0usize, 0usize);
    while let Some(head) = bytes.get(pos..pos + 4) {
        let size = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let Some(entry) = bytes.get(pos + 4..pos + 4 + size) else {
            break;
        };
        if let Some(mut rest) = entry.get(16..)
            && let Some((&count, after)) = rest.split_first()
        {
            rest = after;
            for _ in 0..count {
                let Some((shader_ref, after)) = rest.split_first_chunk::<33>() else {
                    break;
                };
                rest = after;
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&shader_ref[1..]);
                if skipped_shaders.contains(&hash) {
                    skipped_pipelines.insert(idx);
                    break;
                }
            }
        }
        pos += 4 + size;
        idx += 1;
    }
    skipped_pipelines
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Has a process make `these`; how many it made, and how it ended if not well.
fn child(these: &[usize], mut each: impl FnMut(usize, f64, bool)) -> (usize, Option<String>) {
    let list: Vec<String> = these.iter().map(usize::to_string).collect();
    let spawned = std::env::current_exe().and_then(|exe| {
        use std::os::windows::process::CommandExt;
        const IDLE_PRIORITY_CLASS: u32 = 0x40;
        Command::new(exe)
            .args(["warm", "--these", &list.join(",")])
            .env("VICTORY_ISOLATED_PSO", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(IDLE_PRIORITY_CLASS)
            .spawn()
    });
    let Ok(mut process) = spawned else {
        return (these.len(), None);
    };
    let Some(out) = process.stdout.take() else {
        return (these.len(), None);
    };
    let process = Mutex::new(process);
    let (heard, over) = (Mutex::new(Instant::now()), AtomicBool::new(false));
    let hung = AtomicBool::new(false);
    let mut made = 0;
    std::thread::scope(|s| {
        let watchdog = s.spawn(|| {
            loop {
                std::thread::park_timeout(Duration::from_millis(500));
                if over.load(Ordering::Acquire) {
                    return;
                }
                if lock(&heard).elapsed() > LONGEST {
                    hung.store(true, Ordering::Relaxed);
                    let _ = lock(&process).kill();
                    return;
                }
            }
        });
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            *lock(&heard) = Instant::now();
            let mut words = line.split(' ');
            if words.next() == Some("made")
                && let (Some(n), Some(ms), Some(there)) = (words.next(), words.next(), words.next())
                && let (Ok(n), Ok(ms)) = (n.parse(), ms.parse())
            {
                made += 1;
                each(n, ms, there == "1");
            }
        }
        over.store(true, Ordering::Release);
        watchdog.thread().unpark();
    });
    let status = lock(&process).wait();
    let well = status.as_ref().is_ok_and(|s| s.success());
    if well {
        return (these.len(), None);
    }
    let why = if hung.load(Ordering::Relaxed) {
        format!("hung for {} s", LONGEST.as_secs())
    } else {
        status.map_or_else(|e| e.to_string(), |s| format!("{s}"))
    };
    (made, Some(why))
}

/// What such a process does.
fn make(dir: &Path, these: &str) -> Result<()> {
    let these: Vec<usize> = these
        .split(',')
        .map(|n| n.parse().context("--these"))
        .collect::<Result<_>>()?;
    let cfg = victory_core::Config::load()?;
    victory_hle::known_pipelines::use_translations(cfg.cache_subdir("shaders")?);
    let mut out = std::io::stdout();
    known::make(dir, &these, |n, came| {
        let told = match came {
            None => writeln!(out, "at {n}"),
            Some((ms, there)) => writeln!(out, "made {n} {ms:.2} {}", u8::from(there)),
        };
        if told.and_then(|()| out.flush()).is_err() {
            // Whoever asked is gone.
            std::process::exit(1);
        }
    });
    // Without what a run's end does (nothing to save, the host's threads).
    let _ = out.flush();
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_toggle_respects_cli_and_env() {
        assert!(should_build_library_from(false, false, None));
        assert!(should_build_library_from(false, false, Some("1")));
        assert!(!should_build_library_from(false, false, Some("0")));
        assert!(should_build_library_from(true, false, Some("0")));
        assert!(!should_build_library_from(true, true, Some("1")));
    }

    #[test]
    fn parse_bad_keys_handles_comments_and_reasons() {
        let parsed = parse_bad_keys(
            "# comment\n\nAABBCCDD hung for 180 s\n11223344\n  deadbeef exit code: 5\n",
        );
        assert!(parsed.contains("aabbccdd"));
        assert!(parsed.contains("11223344"));
        assert!(parsed.contains("deadbeef"));
        assert_eq!(parsed.len(), 3);
    }

    #[test]
    fn decode_hex_validates_pairs() {
        assert_eq!(decode_hex("00ff0aA5"), Some(vec![0x00, 0xff, 0x0a, 0xa5]));
        assert_eq!(decode_hex(""), Some(Vec::new()));
        assert_eq!(decode_hex("abc"), None);
        assert_eq!(decode_hex("zz"), None);
    }

    #[test]
    fn left_out_indices_skips_matching_compute_and_leave_out_shaders() {
        let dir = std::env::temp_dir().join(format!("victory-warm-leftout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let synth_rt = b"CS_SyntheticRtMarker";
        let synth_act = b"CS_SyntheticActivateMarker01";
        let rt_name = Name {
            len: synth_rt.len(),
            fnv: fnv1a(synth_rt),
        };
        let act_name = Name {
            len: synth_act.len(),
            fnv: fnv1a(synth_act),
        };

        let c_rt = [b"hdr".as_slice(), synth_rt.as_slice(), b"tail".as_slice()].concat();
        let c_normal = b"hdrCS_NormalKernel".to_vec();
        let c_leave = b"hdrLeaveOutShader".to_vec();
        let h_rt = *blake3::hash(&c_rt).as_bytes();
        let h_normal = *blake3::hash(&c_normal).as_bytes();
        let h_leave = *blake3::hash(&c_leave).as_bytes();

        let mut shaders_bin = Vec::new();
        for (stage, hash, data) in [
            (COMPUTE_STAGE, h_rt, &c_rt),
            (COMPUTE_STAGE, h_normal, &c_normal),
            (0u8, h_leave, &c_leave),
        ] {
            shaders_bin.push(stage);
            shaders_bin.extend_from_slice(&hash);
            shaders_bin.extend_from_slice(&(data.len() as u32).to_le_bytes());
            shaders_bin.extend_from_slice(data);
        }
        std::fs::write(dir.join(SHADERS_FILE), &shaders_bin).unwrap();

        let mut pipelines_bin = Vec::new();
        for (idx, (stage, hash)) in [
            (COMPUTE_STAGE, h_rt),
            (COMPUTE_STAGE, h_normal),
            (0u8, h_leave),
        ]
        .into_iter()
        .enumerate()
        {
            let mut entry = vec![idx as u8; 16];
            entry.push(1);
            entry.push(stage);
            entry.extend_from_slice(&hash);
            entry.push(0);
            pipelines_bin.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            pipelines_bin.extend_from_slice(&entry);
        }
        std::fs::write(dir.join(PIPELINES_FILE), &pipelines_bin).unwrap();

        let leave: HashSet<String> = [shader_short_hash(&h_leave)].into_iter().collect();
        let skipped = left_out_indices_with(&dir, &leave, true, false, rt_name, act_name);
        assert!(skipped.contains(&0));
        assert!(!skipped.contains(&1));
        assert!(skipped.contains(&2));

        let none_skipped = left_out_indices_with(&dir, &HashSet::new(), false, false, rt_name, act_name);
        assert!(none_skipped.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
