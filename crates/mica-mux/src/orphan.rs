//! F5-13: daemon-side orphan registration for PTY children.
//!
//! The `mica-mux` daemon is the parent of every pane's PTY child process. If
//! the daemon crashes (uncaught panic, task-manager kill, MSI upgrade), all
//! shells lose their host at once and get re-parented — the exact scenario
//! `mica-core/src/pty.rs` documents as harmful (defterm re-attach, WT popups,
//! `0xC0C0142`-style errors). Until now only `mica-app`'s ConPTY sessions were
//! registered; daemon-spawned children were invisible to any cleanup.
//!
//! Fix shape: reuse **the same registry conventions as `mica-app`
//! (`app/orphan.rs`, 2026-11 T02)** —
//! - same file: `%LOCALAPPDATA%\mica\pty-sessions.txt`, 7-field lines
//!   `mica_pid mica_start child_pid child_start host_pid host_start state`;
//! - same cross-process mutex: `Local\mica-pty-sessions`;
//! - same identity model: `(pid, creation time)` pairs; a record is only
//!   actionable when the identity verifies, PIDs reused by other processes
//!   are never touched.
//!
//! Differences by necessity (log-noted coordination points):
//! - `mica-mux` has no Toolhelp snapshot feature enabled, so it cannot
//!   snapshot-diff the ConPTY host (`conhost`/`OpenConsole`) the way the app
//!   does. Host identity is written as `0/0` (legacy-record semantics: the
//!   app-side sweep only disposes of the *child* and never infers a host).
//! - The app-side startup sweep already disposes of records whose owner
//!   (here: the daemon pid) is dead — that is the shared-sweep coordination,
//!   no app change required. This module additionally lets the daemon clean
//!   dead-owner records at its own startup so a headless deployment without
//!   the GUI app still self-heals.

use std::path::PathBuf;
#[cfg(windows)]
use std::sync::Mutex;

/// Cross-process named mutex (session-local namespace) shared with `mica-app`.
#[cfg(windows)]
const REGISTRY_MUTEX_NAME: &str = "Local\\mica-pty-sessions";

/// In-process registry-op lock (thread level; cross-process via the named mutex).
#[cfg(windows)]
static FILE_LOCK: Mutex<()> = Mutex::new(());

/// `mica-app`'s default registry path (`Registry::default_path` convention).
/// The orphan registry is a Windows/ConPTY mechanism today; the same file
/// convention is kept on other platforms for uniformity.
pub fn default_registry_path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .ok()
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".mica"));
    base.join("mica").join("pty-sessions.txt")
}

/// One registry line, mirroring `mica-app::orphan::SessionRecord`.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrphanRecord {
    pub mica_pid: u32,
    pub mica_start: u64,
    pub child_pid: u32,
    pub child_start: u64,
    pub host_pid: u32,
    pub host_start: u64,
}

#[cfg(any(windows, test))]
fn format_record(r: &OrphanRecord) -> String {
    // state is always `R` (Running) for daemon-tracked sessions; the daemon
    // removes records when the pane is retired, so no Closing lifecycle.
    format!(
        "{} {} {} {} {} {} R",
        r.mica_pid, r.mica_start, r.child_pid, r.child_start, r.host_pid, r.host_start
    )
}

/// Parse a 7-field line (legacy 4-field lines from old app records keep their
/// host=0 shape and are parsed too, since the app owns their lifecycle).
#[cfg(any(windows, test))]
fn parse_record(line: &str) -> Option<OrphanRecord> {
    let toks: Vec<&str> = line.split_whitespace().collect();
    match toks.len() {
        4 => Some(OrphanRecord {
            mica_pid: toks[0].parse().ok()?,
            mica_start: toks[1].parse().ok()?,
            child_pid: toks[2].parse().ok()?,
            child_start: toks[3].parse().ok()?,
            host_pid: 0,
            host_start: 0,
        }),
        7 => Some(OrphanRecord {
            mica_pid: toks[0].parse().ok()?,
            mica_start: toks[1].parse().ok()?,
            child_pid: toks[2].parse().ok()?,
            child_start: toks[3].parse().ok()?,
            host_pid: toks[4].parse().ok()?,
            host_start: toks[5].parse().ok()?,
        }),
        _ => None,
    }
}

/// Pure decision core shared by the real sweep and tests: given one record and
/// identity verdicts for its owner and child, decide the action. Conservative
/// rules mirror `mica-app::plan_sweep`: unverified identities never kill.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepAction {
    /// Owner alive (or unverifiable): leave the record alone.
    Retain,
    /// Owner dead, child identity verified: kill the child, then drop the record.
    KillChild { pid: u32, expect_start: u64 },
    /// Owner dead, child verifiably dead or PID-reused: just drop the record.
    DropRecord,
}

/// Child identity verdicts (mirrors `mica-app`'s `IdState` minus `Unknown`
/// folding: `Unknown` creation-time → retain, per the conservative contract).
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildVerdict {
    Verified,
    Dead,
    Reused,
    Unknown,
}

/// Pure plan for one record. `owner_verified` = owner alive with matching
/// creation time; `owner_unverifiable` = owner alive but creation time unknown.
#[cfg(any(windows, test))]
pub fn plan_record(
    record: &OrphanRecord,
    owner_verified: bool,
    owner_unverifiable: bool,
    child: ChildVerdict,
) -> SweepAction {
    if owner_verified || owner_unverifiable {
        return SweepAction::Retain;
    }
    match child {
        ChildVerdict::Verified => SweepAction::KillChild {
            pid: record.child_pid,
            expect_start: record.child_start,
        },
        ChildVerdict::Dead | ChildVerdict::Reused => SweepAction::DropRecord,
        ChildVerdict::Unknown => SweepAction::Retain,
    }
}

// ---------------------------------------------------------------------------
// Windows implementation (real registry)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod imp {
    use super::{
        ChildVerdict, FILE_LOCK, OrphanRecord, REGISTRY_MUTEX_NAME, SweepAction, format_record,
        parse_record, plan_record,
    };
    use std::io::Write;
    use std::path::Path;
    use windows::Win32::Foundation::{
        CloseHandle, FILETIME, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0,
    };
    use windows::Win32::System::Threading::{
        CreateMutexW, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_TERMINATE, ReleaseMutex, TerminateProcess, WaitForSingleObject,
    };

    /// Handle-guard for the cross-process registry mutex.
    struct RegistryLock(HANDLE);

    fn acquire_registry_lock(timeout_ms: u32) -> Option<RegistryLock> {
        // SAFETY: fixed name; handle held locally, released in Drop.
        unsafe {
            let name = windows::core::HSTRING::from(REGISTRY_MUTEX_NAME);
            let Ok(h) = CreateMutexW(None, false, &name) else {
                return None;
            };
            if h.is_invalid() {
                let _ = CloseHandle(h);
                return None;
            }
            let wait = WaitForSingleObject(h, timeout_ms);
            if wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED {
                let _ = CloseHandle(h);
                return None;
            }
            Some(RegistryLock(h))
        }
    }

    impl Drop for RegistryLock {
        fn drop(&mut self) {
            // SAFETY: acquired in acquire_registry_lock; release then close.
            unsafe {
                let _ = ReleaseMutex(self.0);
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// Creation time (FILETIME 100ns ticks) of `pid`; `None` when the process
    /// is gone or the query fails.
    pub fn query_creation(pid: u32) -> Option<u64> {
        // SAFETY: read-only query; handle closed on every path.
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return None;
            };
            if h == HANDLE::default() {
                return None;
            }
            let mut create = FILETIME::default();
            let mut exit = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            let ok = GetProcessTimes(h, &mut create, &mut exit, &mut kernel, &mut user).is_ok();
            let _ = CloseHandle(h);
            ok.then_some(((create.dwHighDateTime as u64) << 32) | create.dwLowDateTime as u64)
        }
    }

    fn self_id() -> Option<(u32, u64)> {
        let pid = std::process::id();
        query_creation(pid).map(|start| (pid, start))
    }

    fn read_unlocked(path: &Path) -> Vec<OrphanRecord> {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        text.lines().filter_map(parse_record).collect()
    }

    /// Atomic write: temp file + `std::fs::rename` (Rust std on Windows is
    /// `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` — atomic replace, verified in
    /// the F5-14 cross-check). Registry write failures are non-fatal.
    fn write_unlocked(path: &Path, records: &[OrphanRecord]) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut body = String::new();
        for r in records {
            body.push_str(&format_record(r));
            body.push('\n');
        }
        let Ok(mut f) = std::fs::File::create(&tmp) else {
            return;
        };
        if f.write_all(body.as_bytes()).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        let _ = f.sync_all();
        drop(f);
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    fn modify<F: FnOnce(&mut Vec<OrphanRecord>)>(path: &Path, f: F) {
        let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(_xlock) = acquire_registry_lock(5_000) else {
            eprintln!("[mica-mux orphan] registry cross-process lock timeout; op skipped");
            return;
        };
        let mut all = read_unlocked(path);
        f(&mut all);
        write_unlocked(path, &all);
    }

    /// Kill `pid` only when its creation time still matches `expect_start`
    /// (same-handle verification against PID reuse, per the app convention).
    fn terminate_verified(pid: u32, expect_start: u64) -> bool {
        // SAFETY: handle opened locally, times verified and terminated on the
        // same handle, closed on every path.
        unsafe {
            let Ok(h) = OpenProcess(
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                pid,
            ) else {
                return false;
            };
            if h == HANDLE::default() {
                return false;
            }
            let mut create = FILETIME::default();
            let mut exit = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            let times_ok =
                GetProcessTimes(h, &mut create, &mut exit, &mut kernel, &mut user).is_ok();
            let created = ((create.dwHighDateTime as u64) << 32) | create.dwLowDateTime as u64;
            if !times_ok || created != expect_start {
                let _ = CloseHandle(h);
                return false;
            }
            let ok = TerminateProcess(h, 1).is_ok();
            let _ = CloseHandle(h);
            ok
        }
    }

    fn child_verdict(pid: u32, expect_start: u64) -> ChildVerdict {
        match query_creation(pid) {
            None => ChildVerdict::Dead,
            Some(t) if t == expect_start => ChildVerdict::Verified,
            Some(_) => ChildVerdict::Reused,
        }
    }

    pub fn track(path: &Path, record: OrphanRecord) {
        modify(path, |all| {
            all.retain(|r| r.child_pid != record.child_pid);
            all.push(record);
        });
    }

    pub fn remove(path: &Path, child_pid: u32) {
        modify(path, |all| {
            all.retain(|r| r.child_pid != child_pid);
        });
    }

    /// Startup sweep: within one registry transaction, kill (identity-verified)
    /// children whose owner daemon is dead and drop their records.
    pub fn sweep(path: &Path) -> usize {
        let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(_xlock) = acquire_registry_lock(10_000) else {
            eprintln!("[mica-mux orphan] sweep lock timeout; skipped");
            return 0;
        };
        let records = read_unlocked(path);
        if records.is_empty() {
            return 0;
        }
        let total = records.len();
        let self_id = self_id();
        let mut retained: Vec<OrphanRecord> = Vec::with_capacity(total);
        let mut killed = 0usize;
        for rec in records {
            // Never act on records this very process owns mid-sweep.
            if self_id == Some((rec.mica_pid, rec.mica_start)) {
                retained.push(rec);
                continue;
            }
            let owner_alive = query_creation(rec.mica_pid);
            let owner_verified = owner_alive == Some(rec.mica_start);
            let owner_unverifiable = owner_alive.is_some() && !owner_verified;
            let child = child_verdict(rec.child_pid, rec.child_start);
            match plan_record(&rec, owner_verified, owner_unverifiable, child) {
                SweepAction::Retain => retained.push(rec),
                SweepAction::DropRecord => {}
                SweepAction::KillChild { pid, expect_start } => {
                    if terminate_verified(pid, expect_start) {
                        killed += 1;
                        eprintln!(
                            "[mica-mux orphan] killed orphaned shell pid {pid} of dead daemon pid {}",
                            rec.mica_pid
                        );
                    } else {
                        // Kill failed (raced exit / access denied): keep the
                        // record for the next sweep, mirroring the app.
                        retained.push(rec);
                    }
                }
            }
        }
        if retained.len() != total {
            write_unlocked(path, &retained);
        }
        killed
    }
}

#[cfg(windows)]
use imp::{query_creation, remove, sweep, track};

// ---------------------------------------------------------------------------
// Public API (daemon call sites)
// ---------------------------------------------------------------------------

/// Register one pane's host-side child with the orphan registry (`owner` =
/// this daemon process). Covers local shells **and** the host-side relays of
/// tunneled panes (`wsl.exe` / `ssh -tt`, L6/F5-13) — anything that would
/// survive a daemon crash. Callers must invoke this **outside** the daemon's
/// global `ServerState` lock (the registry write does file + cross-process
/// mutex IO); the pane id / child identity is taken under the lock, the write
/// happens after it is released. Best-effort: failures are logged and ignored
/// — the registry is a crash-cleanup aid.
#[cfg(windows)]
pub fn track_child(child_pid: u32) {
    let path = default_registry_path();
    let Some(mica_start) = query_creation(std::process::id()) else {
        return;
    };
    let Some(child_start) = query_creation(child_pid) else {
        return;
    };
    track(
        &path,
        OrphanRecord {
            mica_pid: std::process::id(),
            mica_start,
            child_pid,
            child_start,
            // No Toolhelp snapshot in mica-mux: host identity unknown → the
            // app-side sweep only disposes of the child, never infers a host.
            host_pid: 0,
            host_start: 0,
        },
    );
}

/// Remove the registry entry for a retired pane child (kill already issued by
/// the retirement worker).
#[cfg(windows)]
pub fn remove_child(child_pid: u32) {
    remove(&default_registry_path(), child_pid);
}

/// Startup sweep: clean up children orphaned by a previous daemon instance.
#[cfg(windows)]
pub fn sweep_dead_owners() {
    let path = default_registry_path();
    // Run on a helper thread so a slow registry lock never delays startup.
    let _ = std::thread::Builder::new()
        .name("mica-mux-orphan-sweep".into())
        .spawn(move || {
            let killed = sweep(&path);
            if killed > 0 {
                eprintln!("[mica-mux orphan] startup sweep killed {killed} orphan(s)");
            }
        });
}

#[cfg(not(windows))]
/// Non-Windows stubs: the shared orphan registry is a Windows/ConPTY mechanism
/// today (`mica-app`'s orphan.rs is windows-only as well).
pub fn track_child(_child_pid: u32) {}
#[cfg(not(windows))]
pub fn remove_child(_child_pid: u32) {}
#[cfg(not(windows))]
pub fn sweep_dead_owners() {}

// ---------------------------------------------------------------------------
// Tests (format/parse/plan pure surfaces; real sweeps keep the conservative
// identity contract so they can never target an unrelated process).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_roundtrip_seven_field_line() {
        let rec = OrphanRecord {
            mica_pid: 100,
            mica_start: 10,
            child_pid: 200,
            child_start: 50,
            host_pid: 0,
            host_start: 0,
        };
        let line = format_record(&rec);
        assert!(line.ends_with(" R"), "daemon records are Running: {line}");
        assert_eq!(parse_record(&line), Some(rec));
    }

    #[test]
    fn legacy_app_lines_and_garbage_parse_conservatively() {
        // Legacy 4-field app record → host 0/0, still parseable.
        let legacy = parse_record("7 8 9 10");
        assert_eq!(
            legacy,
            Some(OrphanRecord {
                mica_pid: 7,
                mica_start: 8,
                child_pid: 9,
                child_start: 10,
                host_pid: 0,
                host_start: 0,
            })
        );
        assert_eq!(parse_record("garbage"), None);
        assert_eq!(parse_record(""), None);
    }

    #[test]
    fn plan_keeps_alive_and_unverifiable_owners() {
        let rec = OrphanRecord {
            mica_pid: 100,
            mica_start: 10,
            child_pid: 200,
            child_start: 50,
            host_pid: 0,
            host_start: 0,
        };
        assert_eq!(
            plan_record(&rec, true, false, ChildVerdict::Verified),
            SweepAction::Retain,
            "owner alive: session legal"
        );
        assert_eq!(
            plan_record(&rec, false, true, ChildVerdict::Verified),
            SweepAction::Retain,
            "owner creation time unknown: conservative retain"
        );
    }

    #[test]
    fn plan_kills_only_identity_verified_children_of_dead_owners() {
        let rec = OrphanRecord {
            mica_pid: 100,
            mica_start: 10,
            child_pid: 200,
            child_start: 50,
            host_pid: 0,
            host_start: 0,
        };
        assert_eq!(
            plan_record(&rec, false, false, ChildVerdict::Verified),
            SweepAction::KillChild {
                pid: 200,
                expect_start: 50
            },
            "dead owner + verified child → kill with expected creation time"
        );
        assert_eq!(
            plan_record(&rec, false, false, ChildVerdict::Dead),
            SweepAction::DropRecord
        );
        assert_eq!(
            plan_record(&rec, false, false, ChildVerdict::Reused),
            SweepAction::DropRecord,
            "child pid reused by someone else: never touched, record dropped"
        );
        assert_eq!(
            plan_record(&rec, false, false, ChildVerdict::Unknown),
            SweepAction::Retain,
            "child creation time unqueryable: retain for next sweep"
        );
    }
}
