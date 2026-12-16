#![forbid(unsafe_code)]

//! Three-tier cooperative locking for multi-agent desktop control:
//! - Tier 2 (`exclusive.lock`): held only by explicit `desktop_acquire` leases.
//! - Tier 1 (`fg.lock`): queued per-call foreground/stacking micro-lock.
//! - Cooperative per-window and per-PID claims under `<runtime>/claims/`.
//!
//! Strict lock acquisition order:
//!   window/pid claims (non-blocking) -> exclusive.lock -> fg.lock
//! Because Tier 1 never holds `exclusive.lock` while waiting for `fg.lock`,
//! deadlocks between tiers are impossible.

use crate::{STOP, paused};
use anyhow::{Context, Result, bail, ensure};
use std::collections::HashMap;
use std::fs::{self, File, TryLockError};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

pub const FG_WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);
const PAUSED: &str = "Desktop paused for human use.";
const EXCLUSIVE_BUSY: &str = "Desktop exclusively acquired by another agent. Retry later.";
const FG_BUSY: &str = "Desktop foreground busy. Retry later.";

fn open_lock(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    Ok(File::options()
        .create(true)
        .append(true)
        .read(true)
        .open(path)?)
}

/// Probe whether a Tier-2 exclusive lease (`desktop_acquire`) is currently held.
pub fn exclusive_held(runtime: &Path) -> Result<bool> {
    let file = open_lock(&runtime.join("exclusive.lock"))?;
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(err)) => Err(err.into()),
    }
}

/// Probe whether a foreground operation or exclusive lease currently holds `fg.lock`.
pub fn fg_in_flight(runtime: &Path) -> Result<bool> {
    let file = open_lock(&runtime.join("fg.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(err)) => Err(err.into()),
    }
}

/// Acquire the per-call Tier-1 foreground micro-lock, queuing up to `timeout`
/// behind other Tier-1 calls, while failing fast if paused or if a Tier-2
/// exclusive lease is active.
pub fn acquire_fg(runtime: &Path, timeout: Duration) -> Result<File> {
    ensure!(!STOP.load(Ordering::Relaxed), "Desktop input interrupted.");
    ensure!(!paused(runtime), PAUSED);
    ensure!(!exclusive_held(runtime)?, EXCLUSIVE_BUSY);

    let file = open_lock(&runtime.join("fg.lock"))?;
    let deadline = Instant::now() + timeout;
    loop {
        ensure!(!STOP.load(Ordering::Relaxed), "Desktop input interrupted.");
        ensure!(!paused(runtime), PAUSED);
        ensure!(!exclusive_held(runtime)?, EXCLUSIVE_BUSY);
        match file.try_lock() {
            Ok(()) => {
                // Re-check after acquiring in case pause or desktop_acquire won the race.
                if STOP.load(Ordering::Relaxed) {
                    bail!("Desktop input interrupted.");
                }
                if paused(runtime) {
                    bail!(PAUSED);
                }
                if exclusive_held(runtime)? {
                    bail!(EXCLUSIVE_BUSY);
                }
                return Ok(file);
            }
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    bail!(FG_BUSY);
                }
                thread::sleep(POLL);
            }
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }
    }
}

/// Acquire a Tier-2 exclusive desktop lease (`exclusive.lock` + `fg.lock`).
/// Fails fast against another Tier-2 holder, and drains any single in-flight
/// Tier-1 foreground call up to `drain_timeout`.
pub fn acquire_exclusive_lease(runtime: &Path, drain_timeout: Duration) -> Result<(File, File)> {
    ensure!(!STOP.load(Ordering::Relaxed), "Desktop input interrupted.");
    ensure!(!paused(runtime), PAUSED);

    let exclusive = open_lock(&runtime.join("exclusive.lock"))?;
    exclusive.try_lock().context(EXCLUSIVE_BUSY)?;

    let fg = open_lock(&runtime.join("fg.lock"))?;
    let deadline = Instant::now() + drain_timeout;
    loop {
        ensure!(!STOP.load(Ordering::Relaxed), "Desktop input interrupted.");
        ensure!(!paused(runtime), PAUSED);
        match fg.try_lock() {
            Ok(()) => return Ok((exclusive, fg)),
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    bail!(FG_BUSY);
                }
                thread::sleep(POLL);
            }
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }
    }
}

/// Target extracted from a window-scoped or PID-scoped tool call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClaimTarget {
    Window { window_id: u64, pid: Option<u32> },
    PidOnly(u32),
}

struct WindowEntry {
    _window_lock: File,
    pid: Option<u32>,
    last_used: Instant,
}

struct PidExclusiveEntry {
    _pid_lock: File,
    last_used: Instant,
}

struct SharedPidEntry {
    _pid_lock: File,
    refs: usize,
}

/// Cooperative per-window and per-PID kernel `flock` claims owned by one MCP session.
///
/// Multiple agents may target different windows belonging to the same PID
/// (for example two Chrome windows): each takes `LOCK_SH` on `pid-<pid>.lock`
/// and `LOCK_EX` on its own `window-<id>.lock`. A PID-only call without a
/// `window_id` takes `LOCK_EX` on `pid-<pid>.lock`, preventing ambiguity.
pub struct WindowClaims {
    dir: PathBuf,
    windows: HashMap<u64, WindowEntry>,
    pids: HashMap<u32, PidExclusiveEntry>,
    pid_shared: HashMap<u32, SharedPidEntry>,
}

impl WindowClaims {
    pub fn new(runtime: &Path) -> Self {
        Self {
            dir: runtime.join("claims"),
            windows: HashMap::new(),
            pids: HashMap::new(),
            pid_shared: HashMap::new(),
        }
    }

    fn acquire_pid_shared(&mut self, pid: u32) -> Result<()> {
        if self.pids.contains_key(&pid) {
            // This session already holds exclusive ownership of this PID.
            return Ok(());
        }
        if let Some(entry) = self.pid_shared.get_mut(&pid) {
            entry.refs += 1;
            return Ok(());
        }
        let file = open_lock(&self.dir.join(format!("pid-{pid}.lock")))?;
        file.try_lock_shared()
            .with_context(|| format!("Process {pid} is in use by another agent. Retry later."))?;
        self.pid_shared.insert(
            pid,
            SharedPidEntry {
                _pid_lock: file,
                refs: 1,
            },
        );
        Ok(())
    }

    fn release_pid_shared(&mut self, pid: u32) {
        if let Some(entry) = self.pid_shared.get_mut(&pid) {
            entry.refs = entry.refs.saturating_sub(1);
            if entry.refs == 0 {
                self.pid_shared.remove(&pid);
            }
        }
    }

    pub fn claim(&mut self, target: ClaimTarget) -> Result<()> {
        match target {
            ClaimTarget::Window { window_id, pid } => self.claim_window(window_id, pid),
            ClaimTarget::PidOnly(pid) => self.claim_pid_only(pid),
        }
    }

    pub fn claim_window(&mut self, window_id: u64, pid: Option<u32>) -> Result<()> {
        let now = Instant::now();
        if let Some(existing) = self.windows.get_mut(&window_id) {
            existing.last_used = now;
            if existing.pid.is_none()
                && let Some(p) = pid
            {
                self.acquire_pid_shared(p)?;
                if let Some(entry) = self.windows.get_mut(&window_id) {
                    entry.pid = Some(p);
                }
            }
            return Ok(());
        }

        if let Some(p) = pid {
            self.acquire_pid_shared(p)?;
        }
        let lock_res = open_lock(&self.dir.join(format!("window-{window_id}.lock"))).and_then(
            |file| {
                file.try_lock().with_context(|| {
                    format!(
                        "Window {window_id} is in use by another agent. Retry later or target another window."
                    )
                })?;
                Ok(file)
            },
        );
        match lock_res {
            Ok(window_lock) => {
                self.windows.insert(
                    window_id,
                    WindowEntry {
                        _window_lock: window_lock,
                        pid,
                        last_used: now,
                    },
                );
                Ok(())
            }
            Err(err) => {
                if let Some(p) = pid {
                    self.release_pid_shared(p);
                }
                Err(err)
            }
        }
    }

    pub fn claim_pid_only(&mut self, pid: u32) -> Result<()> {
        let now = Instant::now();
        if let Some(existing) = self.pids.get_mut(&pid) {
            existing.last_used = now;
            return Ok(());
        }
        // If this session already holds a shared lock on `pid` via its own windows,
        // attempt an atomic upgrade on that same fd so we do not self-conflict.
        if let Some(shared) = self.pid_shared.get(&pid) {
            shared._pid_lock.try_lock().with_context(|| {
                format!(
                    "Process {pid} has a window claimed by another agent. Pass an explicit window_id or retry later."
                )
            })?;
            let upgraded = self.pid_shared.remove(&pid).expect("checked present");
            self.pids.insert(
                pid,
                PidExclusiveEntry {
                    _pid_lock: upgraded._pid_lock,
                    last_used: now,
                },
            );
            return Ok(());
        }
        let file = open_lock(&self.dir.join(format!("pid-{pid}.lock")))?;
        file.try_lock().with_context(|| {
            format!(
                "Process {pid} is in use by another agent. Pass an explicit window_id or retry later."
            )
        })?;
        self.pids.insert(
            pid,
            PidExclusiveEntry {
                _pid_lock: file,
                last_used: now,
            },
        );
        Ok(())
    }

    pub fn refresh(&mut self, target: ClaimTarget) {
        let now = Instant::now();
        match target {
            ClaimTarget::Window { window_id, .. } => {
                if let Some(entry) = self.windows.get_mut(&window_id) {
                    entry.last_used = now;
                }
            }
            ClaimTarget::PidOnly(pid) => {
                if let Some(entry) = self.pids.get_mut(&pid) {
                    entry.last_used = now;
                }
            }
        }
    }

    pub fn release_window(&mut self, window_id: u64) -> bool {
        if let Some(entry) = self.windows.remove(&window_id) {
            if let Some(pid) = entry.pid {
                self.release_pid_shared(pid);
            }
            true
        } else {
            false
        }
    }

    pub fn release_all(&mut self) {
        self.windows.clear();
        self.pids.clear();
        self.pid_shared.clear();
    }

    pub fn expire_idle(&mut self, ttl: Duration) {
        let expired_windows: Vec<u64> = self
            .windows
            .iter()
            .filter_map(|(&id, entry)| (entry.last_used.elapsed() >= ttl).then_some(id))
            .collect();
        for id in expired_windows {
            self.release_window(id);
        }

        let expired_pids: Vec<u32> = self
            .pids
            .iter()
            .filter_map(|(&pid, entry)| (entry.last_used.elapsed() >= ttl).then_some(pid))
            .collect();
        for pid in expired_pids {
            self.pids.remove(&pid);
            // If this session still holds specific windows for this PID, re-take shared lock.
            let remaining = self.windows.values().filter(|w| w.pid == Some(pid)).count();
            if remaining > 0
                && let Ok(file) = open_lock(&self.dir.join(format!("pid-{pid}.lock")))
                && file.try_lock_shared().is_ok()
            {
                self.pid_shared.insert(
                    pid,
                    SharedPidEntry {
                        _pid_lock: file,
                        refs: remaining,
                    },
                );
            }
        }
    }

    #[cfg(test)]
    pub fn age_all(&mut self, delta: Duration) {
        for entry in self.windows.values_mut() {
            entry.last_used -= delta;
        }
        for entry in self.pids.values_mut() {
            entry.last_used -= delta;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn fg_queues_behind_tier1_and_fails_fast_on_exclusive() -> Result<()> {
        let dir = tempdir()?;
        let fg1 = acquire_fg(dir.path(), Duration::from_millis(200))?;
        assert!(fg_in_flight(dir.path())?);
        assert!(!exclusive_held(dir.path())?);

        // Second Tier-1 caller waits and succeeds once fg1 drops.
        let path = dir.path().to_owned();
        let waiter = thread::spawn(move || acquire_fg(&path, Duration::from_secs(2)));
        thread::sleep(Duration::from_millis(80));
        drop(fg1);
        let fg2 = waiter.join().unwrap()?;
        drop(fg2);

        // Tier-2 exclusive lease blocks Tier-1 immediately without waiting.
        let lease = acquire_exclusive_lease(dir.path(), Duration::from_secs(1))?;
        assert!(exclusive_held(dir.path())?);
        let start = Instant::now();
        let err = acquire_fg(dir.path(), Duration::from_secs(5)).unwrap_err();
        assert!(err.to_string().contains("exclusively acquired"));
        assert!(start.elapsed() < Duration::from_millis(500));
        // Second Tier-2 also fails fast.
        assert!(acquire_exclusive_lease(dir.path(), Duration::from_secs(1)).is_err());
        drop(lease);
        assert!(!exclusive_held(dir.path())?);
        Ok(())
    }

    #[test]
    fn exclusive_drains_in_flight_tier1_cleanly() -> Result<()> {
        let dir = tempdir()?;
        let fg = acquire_fg(dir.path(), Duration::from_secs(1))?;
        let path = dir.path().to_owned();
        let acquirer =
            thread::spawn(move || acquire_exclusive_lease(&path, Duration::from_secs(2)));
        thread::sleep(Duration::from_millis(80));
        // While Tier-2 is draining, exclusive.lock is already held so new Tier-1 backs off.
        assert!(exclusive_held(dir.path())?);
        assert!(acquire_fg(dir.path(), Duration::from_secs(1)).is_err());
        drop(fg);
        let _lease = acquirer.join().unwrap()?;
        Ok(())
    }

    #[test]
    fn different_windows_of_same_pid_can_be_claimed_concurrently() -> Result<()> {
        let dir = tempdir()?;
        let mut a = WindowClaims::new(dir.path());
        let mut b = WindowClaims::new(dir.path());
        let mut c = WindowClaims::new(dir.path());

        a.claim_window(100, Some(42))?;
        // Same PID (e.g. Chrome), different window ID -> succeeds concurrently!
        b.claim_window(200, Some(42))?;
        // Same window ID -> refused!
        assert!(b.claim_window(100, Some(42)).is_err());
        // PID-only claim with no window_id -> refused while specific windows are claimed!
        assert!(c.claim_pid_only(42).is_err());

        a.release_window(100);
        b.release_window(200);
        // Now PID-only succeeds and blocks window claims from another session.
        c.claim_pid_only(42)?;
        assert!(a.claim_window(100, Some(42)).is_err());
        c.release_all();
        a.claim_window(100, Some(42))?;
        Ok(())
    }

    #[test]
    fn window_claims_expire_when_idle() -> Result<()> {
        let dir = tempdir()?;
        let mut a = WindowClaims::new(dir.path());
        let mut b = WindowClaims::new(dir.path());
        a.claim_window(555, Some(9))?;
        assert!(b.claim_window(555, Some(9)).is_err());
        a.age_all(Duration::from_secs(31));
        a.expire_idle(Duration::from_secs(30));
        b.claim_window(555, Some(9))?;
        Ok(())
    }
}
