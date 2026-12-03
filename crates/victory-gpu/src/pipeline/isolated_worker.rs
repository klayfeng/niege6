//! Multi-Process Isolated Shader/PSO Compilation Coordinator & Crash Quarantine (`VICTORY_ISOLATED_PSO=1`).
//!
//! Maintains a persistent pool of `victory warm --worker` child processes connected over
//! stdin/stdout with a configurable per-pipeline watchdog (`VICTORY_ISOLATED_PSO_TIMEOUT_MS`,
//! default 45,000 ms). If a driver bug triggers an access violation (e.g. `0xc0000005`) or a
//! compiler hang inside a worker, only the child terminates; the parent records the offending
//! pipeline key in `quarantined_pipelines.txt`, immediately respawns a fresh worker, and skips
//! compiling that pipeline in the main game process.
//!
//! The quarantine list also imports `warm-bad.txt` (from offline `victory warm` runs) so known
//! poison pipelines are left out at `Pending::new()` even when `VICTORY_ISOLATED_PSO` is off.

use std::collections::HashSet;
use std::ffi::CString;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::PCSTR;

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

/// Default per-pipeline watchdog timeout before terminating a hung worker subprocess.
pub const DEFAULT_WATCHDOG_MS: u64 = 45_000;

/// Persistent quarantine file beside `host-pipelines.bin`.
pub const QUARANTINE_FILE: &str = "quarantined_pipelines.txt";

/// Offline warm-up crash/hang list beside `host-pipelines.bin`.
const WARM_BAD_FILE: &str = "warm-bad.txt";

/// Verified driver-cached pipelines keyed by [`super::known::fingerprint`].
const WARM_DONE_FILE: &str = "warm-done.txt";

/// Recycle a persistent worker after this many compilations to bound driver compiler RAM.
const MAX_PIPELINES_PER_WORKER: usize = 256;

/// Windows `BELOW_NORMAL_PRIORITY_CLASS` so compiler children never starve render threads.
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

/// Wire payload format version for inline pipeline serialization.
const PAYLOAD_VERSION: u8 = 1;

/// Stage names by index (matching `known.rs`).
const STAGES: [&str; 8] = [
    "vertex",
    "pixel",
    "domain",
    "hull",
    "geometry",
    "compute",
    "amplification",
    "mesh",
];

/// Whether isolated subprocess PSO compilation is requested (`VICTORY_ISOLATED_PSO=1`).
/// Off by default.
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_ISOLATED_PSO").is_some_and(|v| v == "1"))
}

/// Configurable watchdog timeout (`VICTORY_ISOLATED_PSO_TIMEOUT_MS`, default 45,000 ms).
pub fn watchdog_timeout() -> Duration {
    static TIMEOUT: OnceLock<Duration> = OnceLock::new();
    *TIMEOUT.get_or_init(|| {
        let raw = std::env::var("VICTORY_ISOLATED_PSO_TIMEOUT_MS").ok();
        parse_timeout_ms(raw.as_deref())
    })
}

fn parse_timeout_ms(raw: Option<&str>) -> Duration {
    let ms = raw
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_WATCHDOG_MS)
        .max(100);
    Duration::from_millis(ms)
}

/// Number of persistent isolated compiler child processes (`VICTORY_ISOLATED_PSO_WORKERS`).
pub fn pool_size() -> usize {
    static SIZE: OnceLock<usize> = OnceLock::new();
    *SIZE.get_or_init(|| {
        let raw = std::env::var("VICTORY_ISOLATED_PSO_WORKERS").ok();
        parse_pool_size(raw.as_deref(), crate::residency::limited_host_ram())
    })
}

fn parse_pool_size(raw: Option<&str>, limited_ram: bool) -> usize {
    match raw.and_then(|v| v.trim().parse::<usize>().ok()) {
        Some(n) => n.clamp(1, 16),
        None if limited_ram => 1,
        None => 2,
    }
}

/// Extracts the normalized pipeline/shader key from a line of `quarantined_pipelines.txt`
/// or `warm-bad.txt` (which stores `<key> <reason>`), skipping comments and blank lines.
fn parse_key_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let key = trimmed.split_whitespace().next()?;
    (!key.is_empty()).then(|| key.to_ascii_lowercase())
}

/// Persistent set of pipeline keys that previously crashed or timed out a worker process,
/// combined with read-only companion blacklists (such as `warm-bad.txt`).
pub struct QuarantineList {
    path: PathBuf,
    bad: Mutex<HashSet<String>>,
    extra: HashSet<String>,
}

impl QuarantineList {
    #[allow(dead_code)]
    pub fn load(path: impl AsRef<Path>) -> Self {
        Self::load_with_extra(path, &[])
    }

    pub fn load_with_extra(path: impl AsRef<Path>, extra_paths: &[PathBuf]) -> Self {
        let path = path.as_ref().to_path_buf();
        let mut bad = HashSet::new();
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                if let Some(key) = parse_key_line(line) {
                    bad.insert(key);
                }
            }
        }
        let mut extra = HashSet::new();
        for extra_path in extra_paths {
            if let Ok(text) = std::fs::read_to_string(extra_path) {
                for line in text.lines() {
                    if let Some(key) = parse_key_line(line) {
                        extra.insert(key);
                    }
                }
            }
        }
        Self {
            path,
            bad: Mutex::new(bad),
            extra,
        }
    }

    /// Loads `quarantined_pipelines.txt` (writable) and `warm-bad.txt` (read-only) from `dir`.
    pub fn load_from_dir(dir: &Path) -> Self {
        let list = Self::load_with_extra(dir.join(QUARANTINE_FILE), &[dir.join(WARM_BAD_FILE)]);
        let total = list.len();
        if total > 0 {
            tracing::info!(
                total,
                warm_bad = list.extra.len(),
                dir = %dir.display(),
                "loaded quarantined/warm-bad pipeline blacklist"
            );
        }
        list
    }

    pub fn is_quarantined(&self, key: &str) -> bool {
        let normalized = key.trim().to_ascii_lowercase();
        if self.extra.contains(&normalized) {
            return true;
        }
        let guard = self.bad.lock().unwrap_or_else(|e| e.into_inner());
        guard.contains(&normalized)
    }

    pub fn quarantine(&self, key: &str, reason: &str) {
        let normalized = key.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return;
        }
        let mut guard = self.bad.lock().unwrap_or_else(|e| e.into_inner());
        if guard.insert(normalized.clone()) {
            tracing::warn!(pipeline = %normalized, reason, "quarantining crashing/hung pipeline");
            if let Some(parent) = self.path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let mut body =
                String::from("# Pipelines quarantined after isolated worker crash/timeout\n");
            let mut sorted: Vec<&String> = guard.iter().collect();
            sorted.sort();
            for item in sorted {
                body.push_str(item);
                body.push('\n');
            }
            write_text_atomically(&self.path, body.as_bytes());
        }
    }

    pub fn len(&self) -> usize {
        let guard = self.bad.lock().unwrap_or_else(|e| e.into_inner());
        guard.len() + self.extra.iter().filter(|k| !guard.contains(*k)).count()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn write_text_atomically(path: &Path, bytes: &[u8]) {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp-{}-{seq}", std::process::id()));
    let tmp = path.with_file_name(name);
    let written = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::write(path, bytes);
    }
}

/// Process-wide quarantine list backed by the configured pipeline cache folder.
/// Returns `None` if no pipeline cache folder has been configured yet (e.g. unit tests).
pub(crate) fn global_quarantine() -> Option<&'static QuarantineList> {
    static LIST: OnceLock<QuarantineList> = OnceLock::new();
    if let Some(list) = LIST.get() {
        return Some(list);
    }
    let dir = super::library::folder()?;
    Some(LIST.get_or_init(|| QuarantineList::load_from_dir(&dir)))
}

/// Returns true if `key` or any shader hash in `shaders` appears in `warm-bad.txt`
/// or `quarantined_pipelines.txt`.
pub(crate) fn is_pipeline_quarantined(key: &str, shaders: &[Arc<Shader>]) -> bool {
    let Some(list) = global_quarantine() else {
        return false;
    };
    list.is_quarantined(key) || shaders.iter().any(|s| list.is_quarantined(&s.hash))
}

/// Persistent set of pipelines already compiled cleanly for the current translator/driver
/// fingerprint (`warm-done.txt`), so cached pipelines bypass the isolated worker.
struct VerifiedCache {
    path: PathBuf,
    fingerprint: String,
    done: Mutex<HashSet<String>>,
}

impl VerifiedCache {
    fn load(dir: &Path, fingerprint: String) -> Self {
        let path = dir.join(WARM_DONE_FILE);
        let mut done = HashSet::new();
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                if let Some((fp, key)) = line.split_once(' ')
                    && fp == fingerprint
                {
                    let normalized = key.trim().to_ascii_lowercase();
                    if !normalized.is_empty() {
                        done.insert(normalized);
                    }
                }
            }
        }
        Self {
            path,
            fingerprint,
            done: Mutex::new(done),
        }
    }

    fn contains(&self, key: &str) -> bool {
        let normalized = key.trim().to_ascii_lowercase();
        let guard = self.done.lock().unwrap_or_else(|e| e.into_inner());
        guard.contains(&normalized)
    }

    fn record(&self, key: &str) {
        let normalized = key.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return;
        }
        let mut guard = self.done.lock().unwrap_or_else(|e| e.into_inner());
        if guard.insert(normalized.clone()) {
            if let Some(parent) = self.path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
            {
                let _ = writeln!(file, "{} {normalized}", self.fingerprint);
            }
        }
    }
}

fn global_verified() -> Option<&'static VerifiedCache> {
    static VERIFIED: OnceLock<VerifiedCache> = OnceLock::new();
    if let Some(cache) = VERIFIED.get() {
        return Some(cache);
    }
    let dir = super::library::folder()?;
    Some(VERIFIED.get_or_init(|| VerifiedCache::load(&dir, super::known::fingerprint())))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerOutcome {
    Compiled,
    Quarantined,
    Crashed(Option<i32>),
    TimedOut,
    SpawnFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResponseKind {
    Ok,
    ErrorOrMiss,
}

fn parse_worker_response(line: &str, expected_key: &str) -> Option<ResponseKind> {
    if let Some(rest) = line.strip_prefix("OK ") {
        let key = rest.split_whitespace().next()?;
        if key.eq_ignore_ascii_case(expected_key) {
            return Some(ResponseKind::Ok);
        }
    } else if let Some(rest) = line
        .strip_prefix("ERR ")
        .or_else(|| line.strip_prefix("MISS "))
    {
        let key = rest.split_whitespace().next()?;
        if key.eq_ignore_ascii_case(expected_key) {
            return Some(ResponseKind::ErrorOrMiss);
        }
    }
    None
}

struct LiveChild {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    lines: mpsc::Receiver<String>,
    handled: usize,
    exited: bool,
}

impl LiveChild {
    fn spawn(exe: &Path, args: &[String], startup_timeout: Duration) -> Option<Self> {
        let mut child = Command::new(exe)
            .args(args)
            .env("VICTORY_ISOLATED_PSO", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(BELOW_NORMAL_PRIORITY_CLASS)
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let (tx, rx) = mpsc::channel();
        let reader = std::thread::Builder::new()
            .name("victory-iso-read".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
                            if tx.send(trimmed).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        if reader.is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        let mut live = LiveChild {
            child,
            stdin: BufWriter::new(stdin),
            lines: rx,
            handled: 0,
            exited: false,
        };
        // Wait for `READY` so the child has initialized its D3D12 device and entered its loop.
        let deadline = Instant::now() + startup_timeout;
        loop {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                live.terminate();
                return None;
            };
            match live.lines.recv_timeout(rem) {
                Ok(line) if line == "READY" => return Some(live),
                Ok(_) => continue,
                Err(_) => {
                    live.terminate();
                    return None;
                }
            }
        }
    }

    fn send_line(&mut self, line: &str) -> std::io::Result<()> {
        self.stdin.write_all(line.as_bytes())?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()
    }

    fn reap_after_eof(&mut self) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.exited = true;
                    return status.code();
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                _ => {
                    let _ = self.child.kill();
                    let code = self.child.wait().ok().and_then(|s| s.code());
                    self.exited = true;
                    return code;
                }
            }
        }
    }

    fn terminate(&mut self) {
        if !self.exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.exited = true;
        }
    }

    fn retire(mut self) {
        let _ = self.send_line("QUIT");
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    self.exited = true;
                    return;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
        self.terminate();
    }
}

impl Drop for LiveChild {
    fn drop(&mut self) {
        self.terminate();
    }
}

struct PersistentWorker {
    exe: PathBuf,
    args: Vec<String>,
    timeout: Duration,
    live: Option<LiveChild>,
}

impl PersistentWorker {
    fn new(exe: PathBuf, args: Vec<String>, timeout: Duration) -> Self {
        Self {
            exe,
            args,
            timeout,
            live: None,
        }
    }

    fn startup_timeout(&self) -> Duration {
        self.timeout.max(Duration::from_secs(15))
    }

    fn ensure_alive(&mut self) -> bool {
        if let Some(live) = self.live.as_mut() {
            match live.child.try_wait() {
                Ok(None) => return true,
                Ok(Some(_)) => {
                    live.exited = true;
                    self.live = None;
                }
                Err(_) => {
                    self.live = None;
                }
            }
        }
        self.live = LiveChild::spawn(&self.exe, &self.args, self.startup_timeout());
        self.live.is_some()
    }

    fn compile_request(
        &mut self,
        key: &str,
        request_line: &str,
        quarantine: &QuarantineList,
    ) -> WorkerOutcome {
        if quarantine.is_quarantined(key) {
            return WorkerOutcome::Quarantined;
        }
        if !self.ensure_alive() {
            return WorkerOutcome::SpawnFailed;
        }
        // If an idle worker died right before our write, respawn cleanly once before blaming `key`.
        let send_ok = self
            .live
            .as_mut()
            .is_some_and(|live| live.send_line(request_line).is_ok());
        if !send_ok {
            if let Some(mut old) = self.live.take() {
                old.terminate();
            }
            if !self.ensure_alive() {
                return WorkerOutcome::SpawnFailed;
            }
            if self
                .live
                .as_mut()
                .is_none_or(|live| live.send_line(request_line).is_err())
            {
                if let Some(mut old) = self.live.take() {
                    old.terminate();
                }
                return WorkerOutcome::SpawnFailed;
            }
        }

        let deadline = Instant::now() + self.timeout;
        loop {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                if let Some(mut live) = self.live.take() {
                    live.terminate();
                }
                quarantine.quarantine(key, "watchdog_timeout");
                let _ = self.ensure_alive();
                return WorkerOutcome::TimedOut;
            };
            let recv = {
                let Some(live) = self.live.as_mut() else {
                    return WorkerOutcome::SpawnFailed;
                };
                live.lines.recv_timeout(rem)
            };
            match recv {
                Ok(line) => match parse_worker_response(&line, key) {
                    Some(ResponseKind::Ok) => {
                        let retire_now = if let Some(live) = self.live.as_mut() {
                            live.handled += 1;
                            live.handled >= MAX_PIPELINES_PER_WORKER
                        } else {
                            false
                        };
                        if retire_now
                            && let Some(live) = self.live.take()
                        {
                            live.retire();
                        }
                        return WorkerOutcome::Compiled;
                    }
                    Some(ResponseKind::ErrorOrMiss) => {
                        tracing::debug!(pipeline = key, response = %line, "isolated worker declined payload");
                        return WorkerOutcome::SpawnFailed;
                    }
                    None => continue,
                },
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let code = self.live.take().and_then(|mut live| live.reap_after_eof());
                    quarantine.quarantine(key, &format!("worker_crash_{code:?}"));
                    // Immediately bring up a fresh persistent worker for subsequent pipelines.
                    let _ = self.ensure_alive();
                    return WorkerOutcome::Crashed(code);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(mut live) = self.live.take() {
                        live.terminate();
                    }
                    quarantine.quarantine(key, "watchdog_timeout");
                    // Immediately bring up a fresh persistent worker for subsequent pipelines.
                    let _ = self.ensure_alive();
                    return WorkerOutcome::TimedOut;
                }
            }
        }
    }
}

/// Pool of persistent `victory warm --worker` child processes.
pub struct WorkerPool {
    slots: Vec<Mutex<PersistentWorker>>,
    idle: Mutex<Vec<usize>>,
    available: Condvar,
}

struct SlotGuard<'a> {
    pool: &'a WorkerPool,
    idx: usize,
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        let mut idle = self.pool.idle.lock().unwrap_or_else(|e| e.into_inner());
        idle.push(self.idx);
        self.pool.available.notify_one();
    }
}

impl WorkerPool {
    pub fn new(exe: PathBuf, args: Vec<String>, workers: usize, timeout: Duration) -> Self {
        let count = workers.max(1);
        let slots = (0..count)
            .map(|_| Mutex::new(PersistentWorker::new(exe.clone(), args.clone(), timeout)))
            .collect();
        let idle = Mutex::new((0..count).rev().collect());
        Self {
            slots,
            idle,
            available: Condvar::new(),
        }
    }

    fn acquire(&self) -> SlotGuard<'_> {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        let idx = loop {
            if let Some(idx) = idle.pop() {
                break idx;
            }
            idle = self.available.wait(idle).unwrap_or_else(|e| e.into_inner());
        };
        drop(idle);
        SlotGuard { pool: self, idx }
    }

    /// Sends a serialized hex pipeline payload to an idle persistent worker.
    pub fn compile_payload(
        &self,
        key: &str,
        payload_hex: &str,
        quarantine: &QuarantineList,
    ) -> WorkerOutcome {
        if quarantine.is_quarantined(key) {
            return WorkerOutcome::Quarantined;
        }
        let guard = self.acquire();
        let mut worker = self.slots[guard.idx]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let line = format!("P {key} {payload_hex}");
        worker.compile_request(key, &line, quarantine)
    }

    /// Sends a pipeline key lookup request (`K <key>`) to an idle persistent worker.
    #[allow(dead_code)]
    pub fn compile_key(&self, key: &str, quarantine: &QuarantineList) -> WorkerOutcome {
        if quarantine.is_quarantined(key) {
            return WorkerOutcome::Quarantined;
        }
        let guard = self.acquire();
        let mut worker = self.slots[guard.idx]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let line = format!("K {key}");
        worker.compile_request(key, &line, quarantine)
    }
}

fn global_pool() -> Option<&'static WorkerPool> {
    static POOL: OnceLock<Option<WorkerPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let exe = std::env::current_exe().ok()?;
        let workers = pool_size();
        let timeout = watchdog_timeout();
        tracing::info!(
            workers,
            timeout_ms = timeout.as_millis() as u64,
            exe = %exe.display(),
            "isolated PSO persistent worker pool enabled (VICTORY_ISOLATED_PSO=1)"
        );
        Some(WorkerPool::new(
            exe,
            vec!["warm".to_owned(), "--worker".to_owned()],
            workers,
            timeout,
        ))
    })
    .as_ref()
}

/// Pre-warms a pipeline in the persistent isolated worker pool when `VICTORY_ISOLATED_PSO=1`
/// and the pipeline has not yet been verified for the current translator/driver fingerprint.
pub(crate) fn prewarm(
    key: &str,
    shaders: &[Arc<Shader>],
    graphics: Option<&GraphicsState>,
) -> WorkerOutcome {
    let Some(quarantine) = global_quarantine() else {
        return WorkerOutcome::SpawnFailed;
    };
    if quarantine.is_quarantined(key) || shaders.iter().any(|s| quarantine.is_quarantined(&s.hash))
    {
        return WorkerOutcome::Quarantined;
    }
    if let Some(verified) = global_verified()
        && verified.contains(key)
    {
        return WorkerOutcome::Compiled;
    }
    let Some(pool) = global_pool() else {
        return WorkerOutcome::SpawnFailed;
    };
    let Some(payload) = encode_pipeline(shaders, graphics) else {
        return WorkerOutcome::SpawnFailed;
    };
    let hex = encode_hex(&payload);
    let outcome = pool.compile_payload(key, &hex, quarantine);
    if outcome == WorkerOutcome::Compiled
        && let Some(verified) = global_verified()
    {
        verified.record(key);
    }
    outcome
}

/// Compiles a serialized pipeline payload inside `victory warm --worker`.
pub(crate) fn compile_serialized_payload(bytes: &[u8]) -> Result<bool, &'static str> {
    let (shaders, graphics) = decode_pipeline(bytes).ok_or("invalid_pipeline_payload")?;
    let made = HostPipeline::new(&shaders, graphics.as_deref()).is_some();
    Ok(made)
}

/// Runs a one-shot isolated compilation command with a strict watchdog timeout and auto-quarantine.
#[allow(dead_code)]
pub fn run_isolated_compile(
    exe: &Path,
    args: &[&str],
    pipeline_key: &str,
    quarantine: &QuarantineList,
    timeout: Duration,
) -> WorkerOutcome {
    if quarantine.is_quarantined(pipeline_key) {
        return WorkerOutcome::Quarantined;
    }
    let Ok(mut child) = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return WorkerOutcome::SpawnFailed;
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return WorkerOutcome::Compiled,
            Ok(Some(status)) => {
                quarantine.quarantine(pipeline_key, "worker_exit_failure");
                return WorkerOutcome::Crashed(status.code());
            }
            Ok(None) if start.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                quarantine.quarantine(pipeline_key, "watchdog_timeout");
                return WorkerOutcome::TimedOut;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => {
                let _ = child.kill();
                quarantine.quarantine(pipeline_key, "wait_error");
                return WorkerOutcome::Crashed(None);
            }
        }
    }
}

// Wire serialization for `(shaders, graphics)` payloads exchanged with `victory warm --worker`.

macro_rules! graphics_numbers {
    ($g:expr, $f:ident) => {{
        $f!($g.blend.AlphaToCoverageEnable.0);
        $f!($g.blend.IndependentBlendEnable.0);
        for t in &mut $g.blend.RenderTarget {
            $f!(t.BlendEnable.0);
            $f!(t.LogicOpEnable.0);
            $f!(t.SrcBlend.0);
            $f!(t.DestBlend.0);
            $f!(t.BlendOp.0);
            $f!(t.SrcBlendAlpha.0);
            $f!(t.DestBlendAlpha.0);
            $f!(t.BlendOpAlpha.0);
            $f!(t.LogicOp.0);
            $f!(t.RenderTargetWriteMask);
        }
        $f!($g.sample_mask);
        $f!($g.rasterizer.FillMode.0);
        $f!($g.rasterizer.CullMode.0);
        $f!($g.rasterizer.FrontCounterClockwise.0);
        $f!($g.rasterizer.DepthBias);
        $f!($g.rasterizer.DepthClipEnable.0);
        $f!($g.rasterizer.MultisampleEnable.0);
        $f!($g.rasterizer.AntialiasedLineEnable.0);
        $f!($g.rasterizer.ForcedSampleCount);
        $f!($g.rasterizer.ConservativeRaster.0);
        $f!($g.depth.DepthEnable.0);
        $f!($g.depth.DepthWriteMask.0);
        $f!($g.depth.DepthFunc.0);
        $f!($g.depth.StencilEnable.0);
        $f!($g.depth.StencilReadMask);
        $f!($g.depth.StencilWriteMask);
        for face in [&mut $g.depth.FrontFace, &mut $g.depth.BackFace] {
            $f!(face.StencilFailOp.0);
            $f!(face.StencilDepthFailOp.0);
            $f!(face.StencilPassOp.0);
            $f!(face.StencilFunc.0);
        }
        $f!($g.strip_cut.0);
        $f!($g.topology.0);
        $f!($g.targets.NumRenderTargets);
        for format in &mut $g.targets.RTFormats {
            $f!(format.0);
        }
        $f!($g.depth_format.0);
        $f!($g.samples.Count);
        $f!($g.samples.Quality);
    }};
}

fn put_graphics_state(g: &GraphicsState, out: &mut Vec<u8>) -> Option<()> {
    out.push(u8::from(g.depth_bounds));
    for f in [
        g.rasterizer.DepthBiasClamp,
        g.rasterizer.SlopeScaledDepthBias,
    ] {
        out.extend(f.to_le_bytes());
    }
    let mut plain = GraphicsState {
        blend: g.blend,
        sample_mask: g.sample_mask,
        rasterizer: g.rasterizer,
        depth: g.depth,
        strip_cut: g.strip_cut,
        topology: g.topology,
        targets: g.targets,
        depth_format: g.depth_format,
        samples: g.samples,
        ..Default::default()
    };
    macro_rules! write_word {
        ($x:expr) => {
            out.extend(($x as u32).to_le_bytes())
        };
    }
    graphics_numbers!(plain, write_word);
    out.push(u8::try_from(g.inputs.len()).ok()?);
    for (e, name) in g.inputs.iter().zip(&g.names) {
        let name = name.as_bytes();
        out.push(u8::try_from(name.len()).ok()?);
        out.extend(name);
        for v in [
            e.SemanticIndex,
            e.Format.0 as u32,
            e.InputSlot,
            e.AlignedByteOffset,
            e.InputSlotClass.0 as u32,
            e.InstanceDataStepRate,
        ] {
            out.extend(v.to_le_bytes());
        }
    }
    Some(())
}

fn get_graphics_state(bytes: &[u8]) -> Option<GraphicsState> {
    let mut g = GraphicsState::default();
    let (&bounds, mut rest) = bytes.split_first()?;
    g.depth_bounds = bounds != 0;
    let mut next = || {
        let (head, after) = rest.split_first_chunk::<4>()?;
        rest = after;
        Some(u32::from_le_bytes(*head))
    };
    g.rasterizer.DepthBiasClamp = f32::from_bits(next()?);
    g.rasterizer.SlopeScaledDepthBias = f32::from_bits(next()?);
    macro_rules! read_word {
        ($x:expr) => {
            $x = next()? as _
        };
    }
    graphics_numbers!(g, read_word);
    let (&count, mut rest) = rest.split_first()?;
    let mut elements = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        let (&len, after) = rest.split_first()?;
        let (name, after) = after.split_at_checked(usize::from(len))?;
        let (numbers, after) = after.split_first_chunk::<24>()?;
        rest = after;
        let mut v = [0u32; 6];
        for (dst, b) in v.iter_mut().zip(numbers.chunks_exact(4)) {
            *dst = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        }
        elements.push((CString::new(name).ok()?, v));
    }
    if !rest.is_empty() {
        return None;
    }
    g.names = elements.iter().map(|e| e.0.clone()).collect();
    g.inputs = g
        .names
        .iter()
        .zip(&elements)
        .map(|(name, (_, v))| D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(name.as_ptr().cast()),
            SemanticIndex: v[0],
            Format: DXGI_FORMAT(v[1] as i32),
            InputSlot: v[2],
            AlignedByteOffset: v[3],
            InputSlotClass: D3D12_INPUT_CLASSIFICATION(v[4] as i32),
            InstanceDataStepRate: v[5],
        })
        .collect();
    Some(g)
}

pub(crate) fn encode_pipeline(
    shaders: &[Arc<Shader>],
    graphics: Option<&GraphicsState>,
) -> Option<Vec<u8>> {
    let count = u8::try_from(shaders.len()).ok()?;
    let mut out = Vec::new();
    out.push(PAYLOAD_VERSION);
    out.push(count);
    for s in shaders {
        let stage = STAGES.iter().position(|&name| name == s.stage)? as u8;
        let len = u32::try_from(s.container.len()).ok()?;
        out.push(stage);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&s.container);
    }
    out.push(u8::from(graphics.is_some()));
    if let Some(g) = graphics {
        put_graphics_state(g, &mut out)?;
    }
    Some(out)
}

pub(crate) fn decode_pipeline(bytes: &[u8]) -> Option<(Vec<Arc<Shader>>, Option<Box<GraphicsState>>)> {
    let (&version, rest) = bytes.split_first()?;
    if version != PAYLOAD_VERSION {
        return None;
    }
    let (&count, mut rest) = rest.split_first()?;
    let mut shaders = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        let (&stage_idx, after) = rest.split_first()?;
        let stage = *STAGES.get(usize::from(stage_idx))?;
        let (len_bytes, after) = after.split_first_chunk::<4>()?;
        let len = u32::from_le_bytes(*len_bytes) as usize;
        let (container, after) = after.split_at_checked(len)?;
        rest = after;
        shaders.push(super::shader(stage, container));
    }
    let (&has_graphics, rest) = rest.split_first()?;
    let graphics = match has_graphics {
        0 => {
            if !rest.is_empty() {
                return None;
            }
            None
        }
        1 => Some(Box::new(get_graphics_state(rest)?)),
        _ => return None,
    };
    Some((shaders, graphics))
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quarantine_persists_and_blocks_repeated_crashes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(QUARANTINE_FILE);

        let q = QuarantineList::load(&file);
        assert!(!q.is_quarantined("240cb516c1af0bc3"));
        assert!(q.is_empty());
        q.quarantine("240CB516C1AF0BC3", "test_crash");
        assert!(q.is_quarantined("240cb516c1af0bc3"));

        let q2 = QuarantineList::load(&file);
        assert!(q2.is_quarantined("240cb516c1af0bc3"));
        assert_eq!(q2.len(), 1);
    }

    #[test]
    fn quarantine_loads_warm_bad_with_reasons() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(WARM_BAD_FILE),
            "# warm bad list\naabbccdd00112233445566778899aabb hung for 180 s\nFF00112233445566778899AABBCCDDEE exit code: 0xc0000005\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(QUARANTINE_FILE),
            "# isolated\n11223344556677889900aabbccddeeff\n",
        )
        .unwrap();

        let q = QuarantineList::load_from_dir(dir.path());
        assert!(q.is_quarantined("aabbccdd00112233445566778899aabb"));
        assert!(q.is_quarantined("ff00112233445566778899aabbccddee"));
        assert!(q.is_quarantined("11223344556677889900aabbccddeeff"));
        assert!(!q.is_quarantined("00000000000000000000000000000000"));
        assert_eq!(q.len(), 3);
    }

    #[test]
    fn verified_cache_tracks_fingerprint_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(WARM_DONE_FILE),
            "fp1 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nfp2 bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n",
        )
        .unwrap();
        let cache = VerifiedCache::load(dir.path(), "fp1".to_owned());
        assert!(cache.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(!cache.contains("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
        cache.record("CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC");
        assert!(cache.contains("cccccccccccccccccccccccccccccccc"));

        let reloaded = VerifiedCache::load(dir.path(), "fp1".to_owned());
        assert!(reloaded.contains("cccccccccccccccccccccccccccccccc"));
    }

    #[test]
    fn timeout_and_pool_size_parsing() {
        assert_eq!(parse_timeout_ms(None), Duration::from_millis(DEFAULT_WATCHDOG_MS));
        assert_eq!(parse_timeout_ms(Some("0")), Duration::from_millis(DEFAULT_WATCHDOG_MS));
        assert_eq!(parse_timeout_ms(Some("10")), Duration::from_millis(100));
        assert_eq!(parse_timeout_ms(Some(" 60000 ")), Duration::from_millis(60_000));
        assert_eq!(parse_pool_size(None, false), 2);
        assert_eq!(parse_pool_size(None, true), 1);
        assert_eq!(parse_pool_size(Some("0"), false), 1);
        assert_eq!(parse_pool_size(Some("99"), false), 16);
        assert_eq!(parse_pool_size(Some("4"), true), 4);
    }

    #[test]
    fn worker_response_parser_matches_protocol_lines() {
        assert_eq!(
            parse_worker_response("OK aabbccdd 12.34 1", "AABBCCDD"),
            Some(ResponseKind::Ok)
        );
        assert_eq!(
            parse_worker_response("ERR aabbccdd invalid", "aabbccdd"),
            Some(ResponseKind::ErrorOrMiss)
        );
        assert_eq!(
            parse_worker_response("MISS aabbccdd", "aabbccdd"),
            Some(ResponseKind::ErrorOrMiss)
        );
        assert_eq!(parse_worker_response("OK other 1.0 1", "aabbccdd"), None);
        assert_eq!(parse_worker_response("random log line", "aabbccdd"), None);
    }

    #[test]
    fn pipeline_payload_round_trips_through_hex() {
        let mut g = GraphicsState {
            sample_mask: 0x1234_5678,
            depth_bounds: true,
            ..Default::default()
        };
        g.rasterizer.DepthBias = -5;
        g.rasterizer.SlopeScaledDepthBias = 2.5;
        g.targets.NumRenderTargets = 1;
        g.targets.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        g.depth_format = DXGI_FORMAT_D32_FLOAT;
        g.names = vec![CString::new("POSITION").unwrap()];
        g.inputs = vec![D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(g.names[0].as_ptr().cast()),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32B32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 0,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        }];

        let shaders = vec![
            super::super::shader("vertex", b"fake-vs-container"),
            super::super::shader("pixel", b"fake-ps-container"),
        ];
        let encoded = encode_pipeline(&shaders, Some(&g)).unwrap();
        let hex = encode_hex(&encoded);
        let decoded_bytes = decode_hex(&hex).unwrap();
        assert_eq!(decoded_bytes, encoded);
        let (back_shaders, back_g) = decode_pipeline(&decoded_bytes).unwrap();
        assert_eq!(back_shaders.len(), 2);
        assert_eq!(back_shaders[0].stage, "vertex");
        assert_eq!(back_shaders[0].container, b"fake-vs-container");
        assert_eq!(back_shaders[1].stage, "pixel");
        assert_eq!(back_shaders[1].container, b"fake-ps-container");
        assert_eq!(back_g.unwrap().describe(), g.describe());
        // Truncated payload must fail cleanly.
        assert!(decode_pipeline(&decoded_bytes[..decoded_bytes.len() - 1]).is_none());
    }
}
