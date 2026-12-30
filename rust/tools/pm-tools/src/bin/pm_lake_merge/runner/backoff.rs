use pm_domain::MultiMergePendingTask;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

const DETERMINISTIC_BASE_BACKOFF_SECS: u64 = 600;
const DETERMINISTIC_MAX_BACKOFF_SECS: u64 = 3600;
const RETRYABLE_BASE_BACKOFF_SECS: u64 = 30;
const RETRYABLE_MAX_BACKOFF_SECS: u64 = 600;
const STALE_CONFLICT_BACKOFF_SECS: u64 = 5;

#[derive(Debug, Clone)]
struct BackoffEntry {
    merge_version: i32,
    attempts: u32,
    deterministic: bool,
    retry_at: Instant,
    last_error: String,
}

/// Per-`(task_id, merge_version)` cooldown tracker. Automatically resets if a
/// task's `merge_version` advances (e.g. after replanning) or leaves the queue.
#[derive(Debug, Default)]
pub struct BackoffTracker {
    entries: BTreeMap<String, BackoffEntry>,
}

impl BackoffTracker {
    pub fn prune_absent(&mut self, pending: &[MultiMergePendingTask]) {
        let active: BTreeSet<&str> = pending.iter().map(|t| t.task_id.as_str()).collect();
        self.entries.retain(|id, _| active.contains(id.as_str()));
    }

    pub fn cooldown_remaining(
        &mut self,
        task_id: &str,
        merge_version: i32,
        now: Instant,
    ) -> Option<(Duration, String)> {
        let entry = self.entries.get(task_id)?;
        if entry.merge_version != merge_version {
            // Replan bumped merge_version — retry immediately.
            self.entries.remove(task_id);
            return None;
        }
        if now < entry.retry_at {
            Some((
                entry.retry_at.saturating_duration_since(now),
                entry.last_error.clone(),
            ))
        } else {
            None
        }
    }

    pub fn clear(&mut self, task_id: &str) {
        self.entries.remove(task_id);
    }

    pub fn record_deterministic(
        &mut self,
        task_id: &str,
        merge_version: i32,
        now: Instant,
        error: String,
    ) -> Duration {
        let attempts = self.next_attempts(task_id, merge_version, true);
        let shift = attempts.saturating_sub(1).min(4);
        let secs = (DETERMINISTIC_BASE_BACKOFF_SECS.saturating_mul(1u64 << shift))
            .min(DETERMINISTIC_MAX_BACKOFF_SECS);
        let delay = Duration::from_secs(secs);
        self.entries.insert(
            task_id.to_owned(),
            BackoffEntry {
                merge_version,
                attempts,
                deterministic: true,
                retry_at: now + delay,
                last_error: error,
            },
        );
        delay
    }

    pub fn record_retryable(
        &mut self,
        task_id: &str,
        merge_version: i32,
        now: Instant,
        is_stale_conflict: bool,
        error: String,
    ) -> Duration {
        let attempts = self.next_attempts(task_id, merge_version, false);
        let secs = if is_stale_conflict {
            STALE_CONFLICT_BACKOFF_SECS
        } else {
            let shift = attempts.saturating_sub(1).min(6);
            (RETRYABLE_BASE_BACKOFF_SECS.saturating_mul(1u64 << shift))
                .min(RETRYABLE_MAX_BACKOFF_SECS)
        };
        let delay = Duration::from_secs(secs);
        self.entries.insert(
            task_id.to_owned(),
            BackoffEntry {
                merge_version,
                attempts,
                deterministic: false,
                retry_at: now + delay,
                last_error: error,
            },
        );
        delay
    }

    fn next_attempts(&self, task_id: &str, merge_version: i32, deterministic: bool) -> u32 {
        match self.entries.get(task_id) {
            Some(e) if e.merge_version == merge_version && e.deterministic == deterministic => {
                e.attempts.saturating_add(1)
            }
            _ => 1,
        }
    }

    #[cfg(test)]
    pub fn last_error(&self, task_id: &str) -> Option<&str> {
        self.entries.get(task_id).map(|e| e.last_error.as_str())
    }
}
