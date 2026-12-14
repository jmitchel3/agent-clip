//! Live "agent waiting" presence markers stored under `$AGENT_CLIP_DIR/waiters/<id>.<pid>.json`.
//!
//! Any process waiting on a clip (via `agent-clip wait` or MCP `wait_for_command`) creates a
//! marker for the duration of the wait and removes it on drop. Readers verify PID liveness with
//! `kill(pid, 0)` and clean up stale files automatically.

use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
pub struct WaiterInfo {
    pub id: i64,
    pub pid: i32,
    pub agent: String,
    pub deadline_at: f64,
}

pub fn waiters_dir(store_dir: &Path) -> PathBuf {
    store_dir.join("waiters")
}

pub struct WaiterGuard {
    path: PathBuf,
}

impl WaiterGuard {
    pub fn register(store_dir: &Path, id: i64, agent: &str, timeout_secs: f64) -> Option<Self> {
        let dir = waiters_dir(store_dir);
        if !dir.exists() {
            let _ = DirBuilder::new().recursive(true).mode(0o700).create(&dir);
        }
        let pid = std::process::id() as i32;
        let path = dir.join(format!("{id}.{pid}.json"));
        let now = super::now();
        let payload = json!({
            "id": id,
            "pid": pid,
            "agent": agent,
            "started_at": now,
            "deadline_at": now + timeout_secs,
        });
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .ok()?;
        let _ = f.write_all(payload.to_string().as_bytes());
        Some(Self { path })
    }
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn pid_alive(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Active waiters keyed by clip ID (earliest deadline wins if multiple agents wait on one clip).
pub fn active_waiters(store_dir: &Path) -> HashMap<i64, WaiterInfo> {
    let mut out: HashMap<i64, WaiterInfo> = HashMap::new();
    let dir = waiters_dir(store_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return out;
    };
    let now = super::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(info) = serde_json::from_str::<WaiterInfo>(&text) else {
            let _ = fs::remove_file(&path);
            continue;
        };
        // Clean up dead processes or long-expired markers.
        if !pid_alive(info.pid) || (info.deadline_at > 0.0 && now > info.deadline_at + 10.0) {
            let _ = fs::remove_file(&path);
            continue;
        }
        out.entry(info.id)
            .and_modify(|existing| {
                if info.deadline_at < existing.deadline_at {
                    *existing = info.clone();
                }
            })
            .or_insert(info);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiter_guard_registers_and_cleans_up_on_drop() {
        let dir = std::env::temp_dir().join(format!("agent-clip-waiter-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        {
            let _g = WaiterGuard::register(&dir, 42, "claude", 60.0).unwrap();
            let active = active_waiters(&dir);
            assert_eq!(active.get(&42).map(|w| w.agent.as_str()), Some("claude"));
        }
        assert!(active_waiters(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
