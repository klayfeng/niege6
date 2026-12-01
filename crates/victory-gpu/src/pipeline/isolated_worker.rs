//! Multi-Process Isolated Shader/PSO Compilation Coordinator & Crash Quarantine (`VICTORY_ISOLATED_PSO=1`).
//!
//! Runs driver PSO compilation in isolated child worker processes with a strict watchdog
//! timeout. If a driver bug triggers `0xc0000005` or a hang inside a worker, only the
//! child terminates; the parent records the offending pipeline key in a persistent
//! quarantine file (`quarantined_pipelines.txt`) so the main game process never crashes
//! or triggers a `DPC_WATCHDOG_VIOLATION` BSOD.

#![allow(dead_code)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Default per-pipeline watchdog timeout before terminating a hung worker subprocess.
pub const DEFAULT_WATCHDOG_MS: u64 = 4_000;

/// Whether isolated subprocess PSO compilation is requested (`VICTORY_ISOLATED_PSO=1`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_ISOLATED_PSO").is_some_and(|v| v == "1"))
}

/// Persistent set of pipeline keys that previously crashed or timed out a worker process.
pub struct QuarantineList {
    path: PathBuf,
    bad: Mutex<HashSet<String>>,
}

impl QuarantineList {
    pub fn load(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        let mut bad = HashSet::new();
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                let k = line.trim();
                if !k.is_empty() && !k.starts_with('#') {
                    bad.insert(k.to_ascii_lowercase());
                }
            }
        }
        Self { path, bad: Mutex::new(bad) }
    }

    pub fn is_quarantined(&self, key: &str) -> bool {
        let guard = self.bad.lock().unwrap_or_else(|e| e.into_inner());
        guard.contains(&key.to_ascii_lowercase())
    }

    pub fn quarantine(&self, key: &str, reason: &str) {
        let normalized = key.trim().to_ascii_lowercase();
        let mut guard = self.bad.lock().unwrap_or_else(|e| e.into_inner());
        if guard.insert(normalized.clone()) {
            tracing::warn!(pipeline = %normalized, reason, "quarantining crashing/hung pipeline");
            if let Some(parent) = self.path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let mut body = String::from("# Pipelines quarantined after isolated worker crash/timeout\n");
            let mut sorted: Vec<&String> = guard.iter().collect();
            sorted.sort();
            for item in sorted {
                body.push_str(item);
                body.push('\n');
            }
            let _ = std::fs::write(&self.path, body);
        }
    }

    pub fn len(&self) -> usize {
        self.bad.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerOutcome {
    Compiled,
    Quarantined,
    Crashed(Option<i32>),
    TimedOut,
    SpawnFailed,
}

/// Runs an isolated compilation command with a strict watchdog timeout and auto-quarantine.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quarantine_persists_and_blocks_repeated_crashes() {
        let dir = std::env::temp_dir().join(format!("victory-q-test-{}", std::process::id()));
        let file = dir.join("quarantined_pipelines.txt");
        let _ = std::fs::remove_file(&file);

        let q = QuarantineList::load(&file);
        assert!(!q.is_quarantined("240cb516c1af0bc3"));
        q.quarantine("240CB516C1AF0BC3", "test_crash");
        assert!(q.is_quarantined("240cb516c1af0bc3"));

        let q2 = QuarantineList::load(&file);
        assert!(q2.is_quarantined("240cb516c1af0bc3"));
        assert_eq!(q2.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
