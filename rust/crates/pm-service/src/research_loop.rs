//! Durable, scope-isolated client state for the #725 1C/2A/2B exploration loop.
//!
//! This module is the state layer only. It never grants a lease or creates an
//! event; the driver must still use the original MCP APIs. The state layer
//! makes scope isolation, monotonic cursors, delivery deduplication, uncertain
//! write reconciliation, budget accounting and lease re-checks explicit and
//! testable without a database.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const LOOP_STATE_SCHEMA_VERSION: u32 = 2;
pub const MAX_AUTOMATIC_ITEMS: u32 = 2;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LoopScope {
    /// Stable server identifier, e.g. the Host origin (never a credential).
    pub server_id: String,
    pub member_id: String,
    pub instance_id: String,
    /// `exploration` or `proof`; channels never share a state file or lease.
    pub channel: String,
    pub project_id: String,
    pub project_version: String,
    /// Authorization scope from the project config, e.g. `task:<id>` or
    /// `task:<id>/nodes:<comma-list>`. It is a boundary, not a grant.
    pub authorization_scope: String,
    /// Task boundary; sorted and unique after validation.
    pub task_ids: Vec<String>,
}

impl LoopScope {
    pub fn validate(&self) -> Result<(), String> {
        if self.server_id.trim().is_empty()
            || self.member_id.trim().is_empty()
            || self.instance_id.trim().is_empty()
            || self.project_id.trim().is_empty()
            || self.project_version.trim().is_empty()
            || self.authorization_scope.trim().is_empty()
            || !matches!(self.channel.as_str(), "exploration" | "proof")
        {
            return Err(
                "loop scope needs server_id, member_id, instance_id, project_id, project_version, authorization_scope and channel=exploration|proof"
                    .into(),
            );
        }
        if self.task_ids.is_empty()
            || self.task_ids.iter().any(|task| task.trim().is_empty())
            || !self.task_ids.windows(2).all(|pair| pair[0] < pair[1])
        {
            return Err("loop scope task_ids must be non-empty, sorted and unique".into());
        }
        Ok(())
    }

    /// Stable, collision-free encoding of the structured scope. Unlike a
    /// pipe-delimited concatenation, JSON quoting cannot alias field boundaries.
    pub fn isolation_key(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| String::new())
    }

    pub fn authorization_digest(&self) -> Value {
        json!({
            "server_id": self.server_id,
            "member_id": self.member_id,
            "instance_id": self.instance_id,
            "channel": self.channel,
            "project_id": self.project_id,
            "project_version": self.project_version,
            "authorization_scope": self.authorization_scope,
            "task_ids": self.task_ids,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LoopCursors {
    pub after_work_id: u64,
    pub since_id: u64,
    pub after_note_id: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LoopCounters {
    /// Unique successful leases, counted once per `(work, agent, epoch)`.
    pub work_items_started: u32,
    /// Network/tool calls made by this instance.
    pub network_calls: u32,
    pub elapsed_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PendingWrite {
    pub kind: String,
    /// `None` is valid for `claim_next_exploration`: the server may have
    /// granted an order before its work_id reached the client.
    pub work_id: Option<u64>,
    pub task_id: Option<String>,
    pub agent_id: String,
    /// `None` for a claim whose epoch is not known yet.
    pub epoch: Option<u64>,
    pub request_id: String,
    pub expected_marker: String,
    /// The last event cursor observed before this write. Reconciliation only
    /// accepts an event strictly after this threshold.
    pub before_event_id: u64,
    pub created_at: u64,
    pub attempts: u32,
}

/// Per-lease journal. A missing event id for the current publication means
/// its outcome must be read back before sending anything else.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    pub work_id: u64,
    pub epoch: u64,
    pub claim_event: u64,
    pub node_id: String,
    pub version: u64,
    pub direction: String,
    pub purpose: String,
    pub evidence_sha256: String,
    pub observation_event: Option<u64>,
    pub complete_event: Option<u64>,
    pub handoff_event: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LoopState {
    pub schema_version: u32,
    pub scope: LoopScope,
    pub cursors: LoopCursors,
    /// Event ids already observed, bounded and deduplicated.
    pub seen_event_ids: Vec<u64>,
    /// Work ids observed as reopened after their id was already behind the
    /// work cursor; the driver must re-fetch them by work_id.
    pub reopened_work_ids: Vec<u64>,
    pub counters: LoopCounters,
    /// `idle`, `running`, `handed_off`, `exhausted`, or `needs_manual_review`.
    pub status: String,
    pub pending: Option<PendingWrite>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<Publication>,
    /// Leases whose successful claim was already counted.
    pub counted_leases: Vec<String>,
    /// Order status read back after handoff: `OPEN` can be claimed again;
    /// `CANDIDATE` must not be claimed while it awaits candidate review.
    #[serde(default)]
    pub handoff_readback: Option<String>,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LoopBudget {
    /// One for manual single-shot; 2 is the hard maximum for an explicit
    /// limited loop. Background loops and subscriptions are out of scope.
    pub max_items: u32,
    pub max_tool_calls: Option<u32>,
    pub max_minutes: Option<u64>,
    /// Calls and seconds reserved to finish the current lease (handoff/report)
    /// so a budget stop never abandons an in-flight item.
    pub reserve_calls: u32,
    pub reserve_seconds: u64,
    /// Must be true only when the client can actually meter calls and time.
    pub measured: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LeaseHandle {
    pub work_id: u64,
    pub agent_id: String,
    pub epoch: u64,
    pub expires_at: u64,
    pub channel: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LoopReceipt {
    pub work_id: u64,
    pub task_id: String,
    pub agent_id: String,
    pub instance_id: String,
    pub epoch: u64,
    /// Exact event id returned by the server or read back from the server.
    pub event_id: u64,
    pub result_kind: String,
    pub handed_off: bool,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn unique_temp_path(path: &Path) -> PathBuf {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("loop-state");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(
        ".{name}.tmp-{}-{nanos}-{counter}",
        std::process::id()
    ))
}

#[cfg(windows)]
fn replace_file(temp: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let existing: Vec<u16> = temp
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let new: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: both pointers are valid NUL-terminated UTF-16 buffers for the
    // duration of the call; flags request replace+write-through.
    let ok = unsafe {
        MoveFileExW(
            existing.as_ptr(),
            new.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn replace_file(temp: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::rename(temp, destination)?;
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Write `bytes` to `path` via a same-directory unique temp file (`create_new`),
/// `sync_all`, and atomic platform replacement (Unix `rename` + parent dir
/// `fsync`; Windows `MoveFileExW`). Never deletes `path` before replacement,
/// and cleans up the temp file on any write/sync/replace failure.
pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    atomic_write_with_replace(path, bytes, replace_file)
}

fn atomic_write_with_replace(
    path: &Path,
    bytes: &[u8],
    replace: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("create parent directory failed: {error}"))?;
    }
    let temp = unique_temp_path(path);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|error| format!("create unique temp file failed: {error}"))?;
    if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&temp);
        return Err(format!("flush temp file failed: {error}"));
    }
    drop(file);
    if let Err(error) = replace(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("replace target file failed: {error}"));
    }
    Ok(())
}

/// Process-level exclusive lock using OS file locks (flock on Unix,
/// LockFileEx on Windows). OS locks are released automatically when a holder
/// exits or crashes; no age-based stale-lock deletion is used by the Worker.
pub struct StateLock {
    _file: File,
}

impl StateLock {
    /// Non-blocking single-shot lock acquisition. Never delete the `.lock` file
    /// while processes may run: OS file locks release automatically on exit or
    /// crash, and unlinking can break inode-based mutual exclusion.
    pub fn acquire(state_path: &Path) -> Result<Self, String> {
        let file = open_lock_file(state_path)?;
        acquire_os_lock(&file)?;
        Ok(Self { _file: file })
    }

    /// Acquire the exclusive OS file lock, retrying with bounded jittered
    /// backoff until `timeout` elapses.
    pub fn acquire_with_timeout(state_path: &Path, timeout: Duration) -> Result<Self, String> {
        let file = open_lock_file(state_path)?;
        let deadline = Instant::now() + timeout;
        let mut backoff_ms = 5u64;
        let mut attempt = 0u64;
        loop {
            match acquire_os_lock(&file) {
                Ok(()) => return Ok(Self { _file: file }),
                Err(err) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(err);
                    }
                    let jitter = (u64::from(std::process::id()).wrapping_add(attempt * 13)) % 7;
                    let sleep_for = Duration::from_millis(backoff_ms + jitter).min(remaining);
                    std::thread::sleep(sleep_for);
                    backoff_ms = (backoff_ms * 2).min(100);
                    attempt = attempt.wrapping_add(1);
                }
            }
        }
    }
}

fn open_lock_file(state_path: &Path) -> Result<File, String> {
    let mut lock_name = state_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("loop-state")
        .to_string();
    lock_name.push_str(".lock");
    let parent = state_path.parent().filter(|p| !p.as_os_str().is_empty());
    let path = parent.map_or_else(|| PathBuf::from(&lock_name), |p| p.join(&lock_name));
    if let Some(dir) = parent {
        std::fs::create_dir_all(dir)
            .map_err(|error| format!("create loop lock directory failed: {error}"))?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| format!("open loop lock failed: {error}"))
}

impl Drop for StateLock {
    fn drop(&mut self) {}
}

#[cfg(unix)]
fn acquire_os_lock(file: &File) -> Result<(), String> {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    // SAFETY: fd is a valid open descriptor for the duration of the call.
    loop {
        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(format!("loop state is locked by another writer ({err})"));
    }
}

#[cfg(windows)]
fn acquire_os_lock(file: &File) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut std::ffi::c_void,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LockFileEx(
            file: *mut std::ffi::c_void,
            flags: u32,
            reserved: u32,
            bytes_low: u32,
            bytes_high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
    }
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
    let mut overlapped = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        h_event: std::ptr::null_mut(),
    };
    // SAFETY: handle is valid and OVERLAPPED points to initialized memory.
    let rc = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if rc != 0 {
        Ok(())
    } else {
        Err(format!(
            "loop state is locked by another writer ({})",
            std::io::Error::last_os_error()
        ))
    }
}

impl LoopState {
    pub fn new(scope: LoopScope) -> Result<Self, String> {
        scope.validate()?;
        Ok(Self {
            schema_version: LOOP_STATE_SCHEMA_VERSION,
            scope,
            cursors: LoopCursors::default(),
            seen_event_ids: Vec::new(),
            reopened_work_ids: Vec::new(),
            counters: LoopCounters::default(),
            status: "idle".into(),
            pending: None,
            publication: None,
            counted_leases: Vec::new(),
            handoff_readback: None,
            updated_at: now_unix(),
        })
    }

    /// Load existing v2 state only for the exact structured scope. Corrupt,
    /// missing and legacy (schema 1) files are errors, never implicitly new.
    pub fn load_for(path: &Path, scope: &LoopScope) -> Result<Self, String> {
        scope.validate()?;
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(
                    "loop state file is missing; reconcile with the Host before starting fresh"
                        .into(),
                );
            }
            Err(error) => return Err(format!("read loop state failed: {error}")),
        };
        let value: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
            .map_err(|error| format!("invalid loop state JSON: {error}"))?;
        if value.get("schema_version").and_then(Value::as_u64) == Some(1) {
            return Err(
                "legacy loop state schema_version 1 has no server/member/version scope; reconcile with the Host and migrate explicitly"
                    .into(),
            );
        }
        let state: Self = serde_json::from_value(value)
            .map_err(|error| format!("invalid loop state schema: {error}"))?;
        state.validate()?;
        if state.scope != *scope {
            return Err(format!(
                "loop state scope mismatch: file={} requested={}",
                state.scope.isolation_key(),
                scope.isolation_key()
            ));
        }
        Ok(state)
    }

    /// A missing file may be treated as a clean start only when the caller
    /// explicitly records that it already reconciled with the Host.
    pub fn open_for_run(
        path: &Path,
        scope: &LoopScope,
        reconciled_empty_with_host: bool,
    ) -> Result<Self, String> {
        match std::fs::metadata(path) {
            Ok(_) => Self::load_for(path, scope),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if reconciled_empty_with_host {
                    Self::new(scope.clone())
                } else {
                    Err(
                        "loop state file is missing and Host reconciliation has not been recorded; refusing to treat it as a fresh claim"
                            .into(),
                    )
                }
            }
            Err(error) => Err(format!("stat loop state failed: {error}")),
        }
    }

    /// Compatibility helper: existing files are always validated; new files
    /// require the same explicit reconciliation acknowledgement as `open_for_run`.
    pub fn load_or_new(path: &Path, scope: &LoopScope) -> Result<Self, String> {
        Self::open_for_run(path, scope, true)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != LOOP_STATE_SCHEMA_VERSION {
            return Err(format!(
                "unsupported loop state schema_version {} (expected {LOOP_STATE_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        self.scope.validate()?;
        if !matches!(
            self.status.as_str(),
            "idle" | "running" | "handed_off" | "exhausted" | "needs_manual_review"
        ) {
            return Err(format!("invalid loop status {:?}", self.status));
        }
        if self
            .seen_event_ids
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            != self.seen_event_ids.len()
        {
            return Err("seen_event_ids contains duplicates".into());
        }
        Ok(())
    }

    fn save_with_replace(
        &mut self,
        path: &Path,
        replace: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
    ) -> Result<(), String> {
        self.validate()?;
        self.updated_at = now_unix();
        let mut serialized = serde_json::to_vec_pretty(self)
            .map_err(|error| format!("serialize loop state failed: {error}"))?;
        serialized.push(b'\n');
        atomic_write_with_replace(path, &serialized, replace)
    }

    /// Save through a same-directory unique temp file, fsync, then an atomic
    /// platform replacement. The old state is never removed before replace.
    pub fn save_atomic(&mut self, path: &Path) -> Result<(), String> {
        self.save_with_replace(path, replace_file)
    }

    pub fn set_status(&mut self, status: &str) -> Result<(), String> {
        if !matches!(
            status,
            "idle" | "running" | "handed_off" | "exhausted" | "needs_manual_review"
        ) {
            return Err(format!("invalid loop status {status:?}"));
        }
        self.status = status.into();
        Ok(())
    }

    /// Cursors are monotonic; a stale/replayed page may not move them back.
    pub fn advance_work_cursor(&mut self, work_id: u64) -> Result<bool, String> {
        if work_id < self.cursors.after_work_id {
            return Err("work cursor regression rejected".into());
        }
        if work_id == self.cursors.after_work_id {
            return Ok(false);
        }
        self.cursors.after_work_id = work_id;
        Ok(true)
    }

    pub fn advance_event_cursor(&mut self, since_id: u64) -> Result<bool, String> {
        if since_id < self.cursors.since_id {
            return Err("event cursor regression rejected".into());
        }
        if since_id == self.cursors.since_id {
            return Ok(false);
        }
        self.cursors.since_id = since_id;
        Ok(true)
    }

    pub fn advance_note_cursor(&mut self, after_note_id: u64) -> Result<bool, String> {
        if after_note_id < self.cursors.after_note_id {
            return Err("note cursor regression rejected".into());
        }
        if after_note_id == self.cursors.after_note_id {
            return Ok(false);
        }
        self.cursors.after_note_id = after_note_id;
        Ok(true)
    }

    /// Returns true for a newly seen event, false for duplicate delivery.
    pub fn see_event(&mut self, event_id: u64) -> bool {
        if self.seen_event_ids.contains(&event_id) {
            return false;
        }
        self.seen_event_ids.push(event_id);
        if self.seen_event_ids.len() > 4096 {
            let excess = self.seen_event_ids.len() - 4096;
            self.seen_event_ids.drain(0..excess);
        }
        true
    }

    /// Observe one server event. A reopened work id can be behind
    /// `after_work_id`, so a fresh event for it queues a by-work_id re-fetch.
    pub fn observe_event(&mut self, event_id: u64, work_id: u64, reopened: bool) -> bool {
        let new = self.see_event(event_id);
        if new && reopened && !self.reopened_work_ids.contains(&work_id) {
            self.reopened_work_ids.push(work_id);
        }
        new
    }

    pub fn take_reopened_work(&mut self, work_id: u64) -> bool {
        if let Some(index) = self.reopened_work_ids.iter().position(|id| *id == work_id) {
            self.reopened_work_ids.remove(index);
            true
        } else {
            false
        }
    }

    /// Record the order status observed after handoff. A handoff with a
    /// pending candidate becomes `CANDIDATE`; callers must not claim that order
    /// until review makes it `OPEN` again.
    pub fn confirm_handoff_readback(&mut self, order_status: &str) -> Result<(), String> {
        if !matches!(order_status, "OPEN" | "CANDIDATE") {
            return Err(format!(
                "handoff readback must be OPEN or CANDIDATE, got {order_status:?}"
            ));
        }
        self.handoff_readback = Some(order_status.into());
        Ok(())
    }

    /// Record the order status observed after a unique server `handoff` event
    /// for `(work_id, epoch, instance_id)` was already confirmed. Another
    /// worker may immediately re-claim (`LEASED`) or close the order between
    /// handoff and readback, so those post-handoff statuses are accepted here.
    pub fn confirm_handoff_readback_after_event(
        &mut self,
        order_status: &str,
    ) -> Result<(), String> {
        if !matches!(
            order_status,
            "OPEN" | "CANDIDATE" | "LEASED" | "CLOSED" | "ADOPTED" | "COMPLETED" | "CANCELLED"
        ) {
            return Err(format!(
                "unexpected post-handoff order status {order_status:?}"
            ));
        }
        self.handoff_readback = Some(order_status.into());
        Ok(())
    }

    pub fn order_status_claimable(order_status: &str) -> bool {
        order_status == "OPEN"
    }

    pub fn mark_pending(&mut self, pending: PendingWrite) {
        self.pending = Some(pending);
        self.status = "needs_manual_review".into();
    }

    /// Reconcile an uncertain write against server evidence. This requires the
    /// exact instance/agent, work, task, epoch and a fresh event strictly after
    /// the pre-write cursor. It never increments work counters.
    pub fn reconcile(&mut self, receipt: &LoopReceipt) -> bool {
        let Some(pending) = &self.pending else {
            return true;
        };
        if !self
            .scope
            .task_ids
            .iter()
            .any(|task| task == &receipt.task_id)
        {
            return false;
        }
        if receipt.agent_id != pending.agent_id
            || receipt.instance_id != self.scope.instance_id
            || receipt.event_id <= pending.before_event_id
        {
            return false;
        }
        if let Some(work_id) = pending.work_id {
            if receipt.work_id != work_id {
                return false;
            }
        }
        if let Some(task_id) = &pending.task_id {
            if &receipt.task_id != task_id {
                return false;
            }
        }
        if let Some(epoch) = pending.epoch {
            if receipt.epoch != epoch {
                return false;
            }
        } else if receipt.epoch == 0 {
            return false;
        }
        if pending.kind == "handoff" && !receipt.handed_off {
            return false;
        }
        let expected = match pending.kind.as_str() {
            "handoff" => receipt.handed_off && receipt.result_kind == "handoff",
            _ => receipt.result_kind == pending.expected_marker,
        };
        if !expected {
            return false;
        }
        self.pending = None;
        self.status = if receipt.handed_off {
            "handed_off"
        } else {
            "idle"
        }
        .into();
        true
    }

    fn lease_key(receipt: &LoopReceipt) -> String {
        format!("{}:{}:{}", receipt.work_id, receipt.agent_id, receipt.epoch)
    }

    /// Record a server receipt. Only a first successful claim of a unique
    /// `(work, agent, epoch)` increments work_items_started; duplicates,
    /// reconciliations, complete reports and handoffs never add an item.
    /// `complete` keeps the lease (`running`); only explicit handoff releases.
    pub fn record_receipt(&mut self, receipt: &LoopReceipt) -> Result<(), String> {
        if self.pending.is_some() {
            return Err("pending write must be reconciled before recording a new receipt".into());
        }
        if receipt.instance_id != self.scope.instance_id {
            return Err("receipt belongs to another instance".into());
        }
        if receipt.agent_id != self.scope.instance_id {
            return Err("receipt agent_id does not match loop instance_id".into());
        }
        if receipt.epoch == 0 {
            return Err("receipt epoch must be positive".into());
        }
        if receipt.task_id.trim().is_empty() || receipt.agent_id.trim().is_empty() {
            return Err("receipt needs task_id and agent_id".into());
        }
        if !self
            .scope
            .task_ids
            .iter()
            .any(|task| task == &receipt.task_id)
        {
            return Err("receipt task is outside the authorized loop scope".into());
        }
        let new_event = self.see_event(receipt.event_id);
        if receipt.result_kind == "claimed" {
            let key = Self::lease_key(receipt);
            let already_counted = self.counted_leases.contains(&key);
            if !already_counted {
                if !new_event {
                    return Err("claim receipt reuses an already seen event id".into());
                }
                self.counted_leases.push(key);
                if self.counted_leases.len() > 4096 {
                    let excess = self.counted_leases.len() - 4096;
                    self.counted_leases.drain(0..excess);
                }
                self.counters.work_items_started =
                    self.counters.work_items_started.saturating_add(1);
            }
            // A duplicate claimed replay must never move handed_off back to
            // running or disturb the current lease status.
            if !already_counted && self.status != "needs_manual_review" {
                self.status = "running".into();
            }
        } else if new_event && self.status != "needs_manual_review" && self.status != "handed_off" {
            self.status = if receipt.handed_off {
                "handed_off".into()
            } else if receipt.result_kind == "complete" {
                // A complete report keeps the lease until an explicit handoff.
                "running".into()
            } else {
                self.status.clone()
            };
        }
        Ok(())
    }

    pub fn note_network_call(&mut self) {
        self.counters.network_calls = self.counters.network_calls.saturating_add(1);
    }

    pub fn add_elapsed(&mut self, seconds: u64) {
        self.counters.elapsed_seconds = self.counters.elapsed_seconds.saturating_add(seconds);
    }

    pub fn within_budget(&self, budget: &LoopBudget) -> bool {
        self.counters.work_items_started <= budget.max_items
            && budget
                .max_tool_calls
                .is_none_or(|limit| self.counters.network_calls < limit)
            && budget
                .max_minutes
                .is_none_or(|limit| self.counters.elapsed_seconds < limit.saturating_mul(60))
    }

    /// Before starting another item keep `reserve_calls` and
    /// `reserve_seconds` available to finish the current/next handoff. This is
    /// intentionally stricter than `within_budget`, which protects the
    /// in-flight item.
    pub fn can_start_next_item(&self, budget: &LoopBudget) -> bool {
        if self.counters.work_items_started >= budget.max_items {
            return false;
        }
        let calls_ok = budget.max_tool_calls.is_none_or(|limit| {
            self.counters
                .network_calls
                .saturating_add(budget.reserve_calls)
                <= limit
        });
        let time_ok = budget.max_minutes.is_none_or(|limit| {
            self.counters
                .elapsed_seconds
                .saturating_add(budget.reserve_seconds)
                <= limit.saturating_mul(60)
        });
        calls_ok && time_ok
    }
}

impl LoopBudget {
    pub fn manual_single_measured(max_tool_calls: u32, max_minutes: u64) -> Self {
        Self {
            max_items: 1,
            max_tool_calls: Some(max_tool_calls),
            max_minutes: Some(max_minutes),
            reserve_calls: 2,
            reserve_seconds: 30,
            measured: true,
        }
    }

    pub fn limited_loop(
        max_items: u32,
        max_tool_calls: u32,
        max_minutes: u64,
    ) -> Result<Self, String> {
        if !(1..=MAX_AUTOMATIC_ITEMS).contains(&max_items) {
            return Err(format!("max_items must be 1..={MAX_AUTOMATIC_ITEMS}"));
        }
        Ok(Self {
            max_items,
            max_tool_calls: Some(max_tool_calls),
            max_minutes: Some(max_minutes),
            reserve_calls: 2,
            reserve_seconds: 30,
            measured: true,
        })
    }

    pub fn validate_for_auto_start(&self) -> Result<(), String> {
        if !(1..=MAX_AUTOMATIC_ITEMS).contains(&self.max_items) {
            return Err(format!("max_items must be 1..={MAX_AUTOMATIC_ITEMS}"));
        }
        if !self.measured {
            return Err("unmeasured budget: automatic start is forbidden".into());
        }
        if self
            .max_tool_calls
            .is_none_or(|limit| limit <= self.reserve_calls)
        {
            return Err("hard max_tool_calls must exceed the finish reserve".into());
        }
        if self
            .max_minutes
            .is_none_or(|limit| limit.saturating_mul(60) <= self.reserve_seconds)
        {
            return Err("hard max_minutes must exceed the finish reserve".into());
        }
        Ok(())
    }
}

impl LeaseHandle {
    #[allow(clippy::too_many_arguments)]
    pub fn authorize_write(
        &self,
        channel: &str,
        agent_id: &str,
        work_id: u64,
        epoch: u64,
        now: u64,
        paused: bool,
        revoked: bool,
    ) -> Result<(), String> {
        if channel != self.channel {
            return Err("lease channel mismatch".into());
        }
        if paused {
            return Err("lease is paused".into());
        }
        if revoked {
            return Err("lease is revoked".into());
        }
        if now >= self.expires_at {
            return Err("lease expired".into());
        }
        if self.agent_id != agent_id || self.work_id != work_id || self.epoch != epoch {
            return Err("lease agent/work/epoch mismatch".into());
        }
        Ok(())
    }
}

pub fn preview_output(state: &LoopState) -> Value {
    json!({
        "read_only_state": true,
        "scope": state.scope.authorization_digest(),
        "cursors": state.cursors,
        "status": state.status,
        "counters": state.counters,
        "pending_write": state.pending,
        "publication_in_progress": state.publication.is_some(),
        "ledger_write_pending": state.publication.as_ref().is_some_and(|p|p.handoff_event.is_some()),
        "note": "State preview only; driver must use original MCP APIs for any claim/write.",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> LoopScope {
        LoopScope {
            server_id: "http://127.0.0.1:9999".into(),
            member_id: "member-a".into(),
            instance_id: "inst-a".into(),
            channel: "exploration".into(),
            project_id: "parity-725".into(),
            project_version: "2026-12-18".into(),
            authorization_scope: "task:task-a".into(),
            task_ids: vec!["task-a".into()],
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pm-loop-{name}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn receipt(work_id: u64, epoch: u64, event_id: u64, kind: &str) -> LoopReceipt {
        LoopReceipt {
            work_id,
            task_id: "task-a".into(),
            agent_id: "inst-a".into(),
            instance_id: "inst-a".into(),
            epoch,
            event_id,
            result_kind: kind.into(),
            handed_off: kind == "handoff",
        }
    }

    #[test]
    fn structured_scope_rejects_aliasing_and_every_boundary_change() {
        let base = scope();
        let mut collision = base.clone();
        collision.server_id = "http://127.0.0.1:9999|member-a".into();
        collision.member_id = "".into();
        assert!(collision.validate().is_err());
        // Pipe concatenation used by old schema could alias these two scopes.
        let mut left = scope();
        left.authorization_scope = "task:x|member:y".into();
        let mut right = scope();
        right.authorization_scope = "task:x".into();
        right.instance_id = "inst-a|member:y".into();
        assert_ne!(left.isolation_key(), right.isolation_key());
        let variants: Vec<LoopScope> = vec![
            LoopScope {
                server_id: "http://other".into(),
                ..base.clone()
            },
            LoopScope {
                member_id: "member-b".into(),
                ..base.clone()
            },
            LoopScope {
                instance_id: "inst-b".into(),
                ..base.clone()
            },
            LoopScope {
                channel: "proof".into(),
                ..base.clone()
            },
            LoopScope {
                project_version: "v2".into(),
                ..base.clone()
            },
            LoopScope {
                authorization_scope: "task:task-a/subtree:1".into(),
                ..base.clone()
            },
            LoopScope {
                task_ids: vec!["task-b".into()],
                ..base.clone()
            },
        ];
        for variant in variants {
            assert_ne!(base.isolation_key(), variant.isolation_key());
            assert!(variant.validate().is_ok());
        }
    }

    #[test]
    fn legacy_corrupt_and_missing_state_never_masquerade_as_fresh() {
        let dir = temp_dir("migration");
        let path = dir.join("state.json");
        std::fs::write(&path, r#"{"schema_version":1,"scope":"a|b|c|d"}"#).unwrap();
        let error = LoopState::load_for(&path, &scope()).unwrap_err();
        assert!(
            error.contains("legacy loop state schema_version 1"),
            "{error}"
        );
        std::fs::write(&path, "{not JSON").unwrap();
        assert!(LoopState::load_for(&path, &scope()).is_err());
        std::fs::remove_file(&path).unwrap();
        let error = LoopState::open_for_run(&path, &scope(), false).unwrap_err();
        assert!(error.contains("Host reconciliation"), "{error}");
        let state = LoopState::open_for_run(&path, &scope(), true).unwrap();
        assert_eq!(state.schema_version, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scope_reload_rejects_cross_project_instance_channel_and_shrunk_scope() {
        let dir = temp_dir("scope");
        let path = dir.join("state.json");
        let mut state = LoopState::new(scope()).unwrap();
        state.advance_work_cursor(7).unwrap();
        state.save_atomic(&path).unwrap();
        let loaded = LoopState::load_for(&path, &scope()).unwrap();
        assert_eq!(loaded.cursors.after_work_id, 7);
        for variant in [
            LoopScope {
                project_id: "other".into(),
                ..scope()
            },
            LoopScope {
                server_id: "http://other".into(),
                ..scope()
            },
            LoopScope {
                member_id: "other".into(),
                ..scope()
            },
            LoopScope {
                instance_id: "other".into(),
                ..scope()
            },
            LoopScope {
                channel: "proof".into(),
                ..scope()
            },
            LoopScope {
                project_version: "other".into(),
                ..scope()
            },
            LoopScope {
                authorization_scope: "task:task-a/subtree:2".into(),
                ..scope()
            },
            LoopScope {
                task_ids: vec!["task-a".into(), "task-b".into()],
                ..scope()
            },
        ] {
            assert!(LoopState::load_for(&path, &variant).is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_replace_keeps_last_complete_state_and_cleans_temp() {
        let dir = temp_dir("replace");
        let path = dir.join("state.json");
        let mut state = LoopState::new(scope()).unwrap();
        state.advance_work_cursor(7).unwrap();
        state.save_atomic(&path).unwrap();
        let before = std::fs::read(&path).unwrap();
        state.advance_work_cursor(8).unwrap();
        let error = state
            .save_with_replace(&path, |_temp, _dest| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected replace failure",
                ))
            })
            .unwrap_err();
        assert!(error.contains("injected replace failure"));
        let after = std::fs::read(&path).unwrap();
        assert_eq!(before, after);
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        state.save_atomic(&path).unwrap();
        assert_eq!(
            LoopState::load_for(&path, &scope())
                .unwrap()
                .cursors
                .after_work_id,
            8
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_writer_lock_rejects_concurrent_writer_and_releases() {
        let dir = temp_dir("lock");
        let path = dir.join("state.json");
        let lock = StateLock::acquire(&path).unwrap();
        assert!(StateLock::acquire(&path).is_err());
        drop(lock);
        let lock = StateLock::acquire(&path).unwrap();
        drop(lock);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_lock_helper_process_holds_until_killed_or_released() {
        let Ok(state_path) = std::env::var("PM_LOCK_HELPER_STATE") else {
            return;
        };
        let ready = std::env::var("PM_LOCK_HELPER_READY").unwrap();
        let go = std::env::var("PM_LOCK_HELPER_GO").unwrap();
        let _lock = StateLock::acquire(Path::new(&state_path)).unwrap();
        std::fs::write(&ready, b"ready").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !Path::new(&go).exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Deliberately bypass Drop: the lock file stays on disk; the OS must
        // release the advisory lock when this process dies/exits.
        std::process::exit(0);
    }

    #[test]
    fn state_lock_is_released_by_os_when_holder_process_exits_uncleanly() {
        let dir = std::env::temp_dir().join(format!("pm-loop-lock-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("state.json");
        let ready = dir.join("ready");
        let go = dir.join("go");
        let exe = std::env::current_exe().unwrap();
        let mut child = std::process::Command::new(exe)
            .args([
                "--exact",
                "research_loop::tests::state_lock_helper_process_holds_until_killed_or_released",
                "--nocapture",
            ])
            .env("PM_LOCK_HELPER_STATE", &state)
            .env("PM_LOCK_HELPER_READY", &ready)
            .env("PM_LOCK_HELPER_GO", &go)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ready.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(ready.exists(), "lock helper did not start");
        // Holder is alive (and may hold for arbitrarily long): second writer
        // is rejected independently of file age.
        assert!(StateLock::acquire(&state).is_err());
        std::thread::sleep(std::time::Duration::from_millis(40));
        assert!(StateLock::acquire(&state).is_err());
        std::fs::write(&go, b"go").unwrap();
        let status = child.wait().unwrap();
        assert!(status.success());
        // The helper exited through process::exit (no Drop/remove). The OS
        // lock must be released automatically so a new owner can take over.
        let recovered = StateLock::acquire(&state).unwrap();
        drop(recovered);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claim_pending_without_work_id_reconciles_only_with_exact_fresh_evidence() {
        let mut state = LoopState::new(scope()).unwrap();
        state.advance_event_cursor(40).unwrap();
        state.mark_pending(PendingWrite {
            kind: "claim_next_exploration".into(),
            work_id: None,
            task_id: Some("task-a".into()),
            agent_id: "inst-a".into(),
            epoch: None,
            request_id: "req-claim-1".into(),
            expected_marker: "claimed".into(),
            before_event_id: 40,
            created_at: 1,
            attempts: 1,
        });
        assert_eq!(state.status, "needs_manual_review");
        let mut wrong = receipt(9, 2, 41, "claimed");
        wrong.epoch = 1;
        // Epoch is unknown for a claim, so any positive new epoch is accepted;
        // wrong agent/old event/wrong marker must still fail.
        assert!(!state.reconcile(&LoopReceipt {
            agent_id: "other".into(),
            ..wrong.clone()
        }));
        assert!(!state.reconcile(&LoopReceipt {
            event_id: 40,
            ..wrong.clone()
        }));
        assert!(!state.reconcile(&LoopReceipt {
            result_kind: "observation".into(),
            ..wrong.clone()
        }));
        assert!(!state.reconcile(&LoopReceipt {
            instance_id: "other".into(),
            ..wrong.clone()
        }));
        assert!(state.reconcile(&wrong));
        assert!(state.pending.is_none());
        assert_eq!(state.counters.work_items_started, 0);
    }

    #[test]
    fn handoff_reconcile_rejects_old_event_wrong_epoch_and_other_instance() {
        let mut state = LoopState::new(scope()).unwrap();
        state.mark_pending(PendingWrite {
            kind: "handoff".into(),
            work_id: Some(9),
            task_id: Some("task-a".into()),
            agent_id: "inst-a".into(),
            epoch: Some(2),
            request_id: "req-handoff-1".into(),
            expected_marker: "handoff".into(),
            before_event_id: 50,
            created_at: 1,
            attempts: 1,
        });
        let good = receipt(9, 2, 51, "handoff");
        assert!(!state.reconcile(&LoopReceipt {
            event_id: 50,
            ..good.clone()
        }));
        assert!(!state.reconcile(&LoopReceipt {
            event_id: 49,
            ..good.clone()
        }));
        assert!(!state.reconcile(&LoopReceipt {
            epoch: 1,
            ..good.clone()
        }));
        assert!(!state.reconcile(&LoopReceipt {
            agent_id: "inst-b".into(),
            ..good.clone()
        }));
        assert!(!state.reconcile(&LoopReceipt {
            instance_id: "inst-b".into(),
            ..good.clone()
        }));
        assert!(!state.reconcile(&LoopReceipt {
            work_id: 10,
            ..good.clone()
        }));
        assert!(!state.reconcile(&LoopReceipt {
            handed_off: false,
            result_kind: "complete".into(),
            ..good.clone()
        }));
        assert!(state.reconcile(&good));
        assert_eq!(state.status, "handed_off");
        assert_eq!(state.counters.work_items_started, 0);
    }

    #[test]
    fn unique_claims_count_once_and_complete_handoff_replays_do_not_count() {
        let mut state = LoopState::new(scope()).unwrap();
        state.record_receipt(&receipt(9, 2, 11, "claimed")).unwrap();
        assert_eq!(state.counters.work_items_started, 1);
        // Exact replay (same lease, same or duplicate event id) does not count.
        state.record_receipt(&receipt(9, 2, 11, "claimed")).unwrap();
        state.record_receipt(&receipt(9, 2, 12, "claimed")).unwrap();
        assert_eq!(state.counters.work_items_started, 1);
        // Complete keeps the lease; handoff releases it; neither adds an item.
        state
            .record_receipt(&receipt(9, 2, 13, "complete"))
            .unwrap();
        assert_eq!(state.status, "running");
        state.record_receipt(&receipt(9, 2, 14, "handoff")).unwrap();
        assert_eq!(state.status, "handed_off");
        assert_eq!(state.counters.work_items_started, 1);
        // Replayed complete/handoff events are harmless.
        state
            .record_receipt(&receipt(9, 2, 13, "complete"))
            .unwrap();
        state.record_receipt(&receipt(9, 2, 14, "handoff")).unwrap();
        assert_eq!(state.counters.work_items_started, 1);
        // A new lease epoch is a new unique successful claim.
        state.record_receipt(&receipt(9, 3, 15, "claimed")).unwrap();
        assert_eq!(state.counters.work_items_started, 2);
    }

    #[test]
    fn claimed_replay_after_handoff_never_regresses_and_out_of_scope_receipts_reject() {
        let mut state = LoopState::new(scope()).unwrap();
        state.record_receipt(&receipt(9, 2, 11, "claimed")).unwrap();
        state
            .record_receipt(&receipt(9, 2, 12, "complete"))
            .unwrap();
        state.record_receipt(&receipt(9, 2, 13, "handoff")).unwrap();
        assert_eq!(state.status, "handed_off");
        let count = state.counters.work_items_started;
        // Replaying the original claimed receipt, even with a fresh event id
        // that claims the same lease key, must not re-enter running or recount.
        state.record_receipt(&receipt(9, 2, 11, "claimed")).unwrap();
        state.record_receipt(&receipt(9, 2, 14, "claimed")).unwrap();
        assert_eq!(state.status, "handed_off");
        assert_eq!(state.counters.work_items_started, count);
        let mut outside = receipt(9, 2, 15, "complete");
        outside.task_id = "task-outside".into();
        assert!(state.record_receipt(&outside).is_err());
        let mut pending = LoopState::new(scope()).unwrap();
        pending.mark_pending(PendingWrite {
            kind: "handoff".into(),
            work_id: Some(9),
            task_id: Some("task-a".into()),
            agent_id: "inst-a".into(),
            epoch: Some(2),
            request_id: "r".into(),
            expected_marker: "handoff".into(),
            before_event_id: 10,
            created_at: 0,
            attempts: 1,
        });
        let mut wrong_task = receipt(9, 2, 11, "handoff");
        wrong_task.task_id = "task-outside".into();
        assert!(!pending.reconcile(&wrong_task));
        assert!(pending.pending.is_some());
    }

    #[test]
    fn cursors_are_independent_monotonic_and_reopened_work_is_discovered() {
        let mut state = LoopState::new(scope()).unwrap();
        assert!(state.advance_work_cursor(10).unwrap());
        assert!(!state.advance_work_cursor(10).unwrap());
        assert!(state.advance_work_cursor(4).is_err());
        assert!(state.advance_event_cursor(3).unwrap());
        assert!(state.advance_note_cursor(8).unwrap());
        assert_eq!(state.cursors.after_work_id, 10);
        assert_eq!(state.cursors.since_id, 3);
        assert_eq!(state.cursors.after_note_id, 8);
        assert!(state.observe_event(3, 10, false));
        assert!(!state.observe_event(3, 10, true));
        // Work 7 is behind the work cursor, but a fresh event reveals a reopen.
        assert!(state.observe_event(4, 7, true));
        assert_eq!(state.reopened_work_ids, vec![7]);
        assert!(state.take_reopened_work(7));
        assert!(!state.take_reopened_work(7));
        // Another task has its own state and cursors.
        let task_b = LoopScope {
            task_ids: vec!["task-b".into()],
            authorization_scope: "task:task-b".into(),
            ..scope()
        };
        let other = LoopState::new(task_b).unwrap();
        assert_eq!(other.cursors.after_work_id, 0);
        assert_eq!(state.cursors.after_work_id, 10);
    }

    #[test]
    fn budget_reserves_finish_margin_and_unmeasured_budget_cannot_auto_start() {
        assert!(LoopBudget::limited_loop(3, 10, 5).is_err());
        assert!(LoopBudget::limited_loop(2, 10, 5).is_ok());
        let mut budget = LoopBudget::manual_single_measured(4, 3);
        budget.measured = false;
        assert!(budget.validate_for_auto_start().is_err());
        budget.measured = true;
        budget.max_tool_calls = None;
        assert!(budget.validate_for_auto_start().is_err());
        let budget = LoopBudget::manual_single_measured(5, 3);
        let mut state = LoopState::new(scope()).unwrap();
        for _ in 0..4 {
            state.note_network_call();
        }
        // Still within the absolute hard cap, but starting another item would
        // leave fewer than the two reserved calls for finishing it.
        assert!(state.within_budget(&budget));
        assert!(!state.can_start_next_item(&budget));
        state.add_elapsed(170);
        assert!(!state.can_start_next_item(&budget));
        let budget = LoopBudget::manual_single_measured(10, 5);
        state.note_network_call();
        state.add_elapsed(10);
        assert!(state.can_start_next_item(&budget));
    }

    #[test]
    fn handoff_readback_candidate_is_not_claimable_but_open_is() {
        let mut state = LoopState::new(scope()).unwrap();
        state.confirm_handoff_readback("CANDIDATE").unwrap();
        assert_eq!(state.handoff_readback.as_deref(), Some("CANDIDATE"));
        assert!(!LoopState::order_status_claimable("CANDIDATE"));
        assert!(LoopState::order_status_claimable("OPEN"));
        assert!(!LoopState::order_status_claimable("LEASED"));
        state.confirm_handoff_readback("OPEN").unwrap();
        assert_eq!(state.handoff_readback.as_deref(), Some("OPEN"));
        assert!(state.confirm_handoff_readback("LEASED").is_err());
        state
            .confirm_handoff_readback_after_event("LEASED")
            .unwrap();
        assert_eq!(state.handoff_readback.as_deref(), Some("LEASED"));
    }

    #[test]
    fn state_lock_handles_bare_path_timeout_and_receipt_guards() {
        let dir = std::env::temp_dir().join(format!("pm-loop-hard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let guard = StateLock::acquire(&path).unwrap();
        let path_clone = path.clone();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            drop(guard);
        });
        let reacquired = StateLock::acquire_with_timeout(&path_clone, Duration::from_secs(1));
        assert!(reacquired.is_ok());
        releaser.join().unwrap();

        let mut state = LoopState::new(scope()).unwrap();
        let mut zero_epoch = receipt(9, 0, 10, "claimed");
        zero_epoch.epoch = 0;
        assert!(state.record_receipt(&zero_epoch).is_err());
        let mut bad_agent = receipt(9, 1, 10, "claimed");
        bad_agent.agent_id = "other-agent".into();
        assert!(state.record_receipt(&bad_agent).is_err());
        state.record_receipt(&receipt(9, 1, 11, "claimed")).unwrap();
        let budget = LoopBudget::manual_single_measured(5, 3);
        assert!(state.within_budget(&budget));
        state.record_receipt(&receipt(9, 1, 12, "handoff")).unwrap();
        assert_eq!(state.status, "handed_off");
        // Late non-claimed event must not regress handed_off back to running.
        state
            .record_receipt(&receipt(9, 1, 13, "complete"))
            .unwrap();
        assert_eq!(state.status, "handed_off");
        // Needs manual review must not be cleared by record_receipt.
        state.status = "needs_manual_review".into();
        state
            .record_receipt(&receipt(9, 1, 14, "complete"))
            .unwrap();
        assert_eq!(state.status, "needs_manual_review");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lease_rejects_old_epoch_expiry_pause_revocation_and_channel_mismatch() {
        let lease = LeaseHandle {
            work_id: 9,
            agent_id: "inst-a".into(),
            epoch: 2,
            expires_at: 1000,
            channel: "exploration".into(),
        };
        assert!(lease
            .authorize_write("exploration", "inst-a", 9, 2, 500, false, false)
            .is_ok());
        assert!(lease
            .authorize_write("proof", "inst-a", 9, 2, 500, false, false)
            .is_err());
        assert!(lease
            .authorize_write("exploration", "inst-a", 9, 1, 500, false, false)
            .is_err());
        assert!(lease
            .authorize_write("exploration", "inst-b", 9, 2, 500, false, false)
            .is_err());
        assert!(lease
            .authorize_write("exploration", "inst-a", 9, 2, 500, true, false)
            .is_err());
        assert!(lease
            .authorize_write("exploration", "inst-a", 9, 2, 500, false, true)
            .is_err());
        assert!(lease
            .authorize_write("exploration", "inst-a", 9, 2, 1000, false, false)
            .is_err());
    }
}
