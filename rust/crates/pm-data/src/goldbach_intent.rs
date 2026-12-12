//! Local-only Goldbach submit intents in the shared v1 runtime setting.
use crate::{DataError, PgPoolHandle};
use pm_domain::submission_identity::SubmissionIdentity;
use serde_json::{json, Value};

const OUTBOX: &str = "goldbach_outbox";
const COUNTERS: [&str; 7] = [
    "enqueued",
    "duplicate_suppressed",
    "dispatched",
    "reconciled",
    "reconciled_from_recovery",
    "retried",
    "dead_lettered",
];

/// Metadata from an already verified submission. No arbitrary payload or caller-supplied key.
#[derive(Clone, Copy)]
pub struct SubmissionIntent<'a> {
    pub task_id: &'a str,
    pub merge_version: i32,
    pub head: &'a str,
    pub submit_format: &'a str,
    pub source_sha256: &'a str,
    pub kproof_sha256: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct EnqueueResult {
    pub identity: SubmissionIdentity,
    pub created: bool,
    pub outbox_version: i64,
}

fn invalid() -> DataError {
    DataError::Conflict("invalid or inconsistent Goldbach submission intent".into())
}

fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl SubmissionIntent<'_> {
    fn identity(&self, now: f64) -> Result<SubmissionIdentity, DataError> {
        let valid_format = match (self.submit_format, self.kproof_sha256) {
            ("source", None | Some("")) => true,
            ("kproof", Some(hash)) => lower_hex(hash, 64),
            _ => false,
        };
        if !now.is_finite()
            || now < 0.
            || self.merge_version < 0
            || !lower_hex(self.head, 40)
            || !lower_hex(self.source_sha256, 64)
            || !valid_format
        {
            return Err(invalid());
        }
        SubmissionIdentity::derive(
            self.task_id,
            self.head,
            self.submit_format,
            self.source_sha256,
            self.kproof_sha256,
        )
        .ok_or_else(invalid)
    }

    fn record(
        &self,
        doc: &mut Value,
        id: &SubmissionIdentity,
        now: f64,
    ) -> Result<bool, DataError> {
        if doc["schema_version"] != 1 || !doc["entries"].is_object() {
            return Err(invalid());
        }
        let key = &id.idempotency_key;
        let existing = doc["entries"].get(key);
        let created = existing.is_none();
        if let Some(entry) = existing {
            // Merge version and timestamps are not part of the identity. A retry
            // must keep the first payload, including after a terminal transition.
            if entry["action"] != "submit"
                || entry["task_id"] != self.task_id
                || entry["idempotency_key"] != key.as_str()
                || entry["submission_uuid"] != id.submission_uuid
                || entry["artifact_sha256"] != id.artifact_sha256
                || entry["payload"]["head"] != self.head
                || entry["payload"]["submit_format"] != self.submit_format
                || entry["payload"]["version"].as_u64().is_none()
                || !entry["history"].is_array()
                || !matches!(
                    entry["state"].as_str(),
                    Some(
                        "PENDING"
                            | "DISPATCHING"
                            | "REMOTE_ACCEPTED"
                            | "RECONCILED"
                            | "FAILED_RETRYABLE"
                            | "FAILED_TERMINAL"
                    )
                )
            {
                return Err(invalid());
            }
        } else {
            doc["entries"][key] = json!({
                "idempotency_key": key, "submission_uuid": id.submission_uuid,
                "action": "submit", "task_id": self.task_id, "artifact_sha256": id.artifact_sha256,
                "attempt_scope": "", "state": "PENDING", "attempts": 0, "max_attempts": 5,
                "next_retry_at": 0.0, "remote_ref": "", "last_error": "", "error_class": "",
                "payload": {"version": self.merge_version, "head": self.head, "submit_format": self.submit_format},
                "metadata": {}, "created_at": now, "updated_at": now,
                "history": [{"state": "PENDING", "at": now, "reason": "enqueued"}]
            });
        }

        // Older v1 rows can omit counters. Never reset malformed or overflowing counts.
        let changed = if created {
            "enqueued"
        } else {
            "duplicate_suppressed"
        };
        let stats = doc["stats"].as_object_mut().ok_or_else(invalid)?;
        for name in COUNTERS {
            let counter = stats.entry(name).or_insert(json!(0));
            let count = counter.as_u64().ok_or_else(invalid)?;
            if name == changed {
                *counter = json!(count.checked_add(1).ok_or_else(invalid)?);
            }
        }
        Ok(created)
    }
}

/// Persist a single submit intent. A duplicate only increments the suppression
/// counter and setting version. Neither path changes gateway jobs or schedules work.
pub async fn enqueue(
    pool: &PgPoolHandle,
    intent: SubmissionIntent<'_>,
    now: f64,
) -> Result<EnqueueResult, DataError> {
    let identity = intent.identity(now)?;
    let mut tx = pool
        .pool()
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE")
        .await?;
    // An unmigrated configured schema must never fall through to public.
    sqlx::query(
        "SELECT pg_catalog.set_config('search_path',pg_catalog.quote_ident(current_schema()),true)",
    )
    .execute(&mut *tx)
    .await?;

    // FOR UPDATE serializes writers once the row exists. If another writer
    // inserts first, READ COMMITTED lets the next SELECT see its committed row.
    for _ in 0..2 {
        let row = sqlx::query_as::<_, (String, i64)>(
            "SELECT value, version FROM runtime_settings WHERE name=$1 FOR UPDATE",
        )
        .bind(OUTBOX)
        .fetch_optional(&mut *tx)
        .await?;
        let (mut doc, version) = match row {
            Some((raw, version)) if version > 0 => {
                (serde_json::from_str(&raw).map_err(|_| invalid())?, version)
            }
            Some(_) => return Err(invalid()),
            None => (json!({"schema_version": 1, "entries": {}, "stats": {}}), 0),
        };
        let created = intent.record(&mut doc, &identity, now)?;
        let outbox_version = version.checked_add(1).ok_or_else(invalid)?;
        if version == 0 {
            let insert = sqlx::query(
                "INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1)
                 ON CONFLICT(name) DO NOTHING",
            )
            .bind(OUTBOX)
            .bind(doc.to_string())
            .execute(&mut *tx)
            .await?;
            if insert.rows_affected() == 0 {
                continue;
            }
        } else {
            let update = sqlx::query(
                "UPDATE runtime_settings SET value=$2,version=version+1
                 WHERE name=$1 AND version=$3",
            )
            .bind(OUTBOX)
            .bind(doc.to_string())
            .bind(version)
            .execute(&mut *tx)
            .await?;
            if update.rows_affected() != 1 {
                return Err(invalid());
            }
        }
        tx.commit().await?;
        return Ok(EnqueueResult {
            identity,
            created,
            outbox_version,
        });
    }
    Err(invalid())
}

/// Reserve one local attempt after the caller has revalidated policy, checkout,
/// verified source and account. This transition does not authorize remote I/O.
/// If the process dies after commit, leave DISPATCHING for receipt recovery.
pub async fn reserve_attempt(
    pool: &PgPoolHandle,
    intent: SubmissionIntent<'_>,
    account: &str,
    expected_jobs: i64,
    expected_outbox: i64,
    now: f64,
) -> Result<Option<i64>, DataError> {
    let identity = intent.identity(now)?;
    if expected_jobs < 1 || expected_outbox < 1 || account.trim().is_empty() {
        return Err(invalid());
    }
    let key = &identity.idempotency_key;
    let mut tx = pool.begin_read_write().await?;
    super::goldbach_receipt::isolate_schema(&mut tx).await?;
    let (jobs, j) = super::goldbach_receipt::load(&mut tx, "goldbach_gateway_jobs", true).await?;
    let (mut doc, o) = super::goldbach_receipt::load(&mut tx, OUTBOX, true).await?;
    if (j, o) != (expected_jobs, expected_outbox) || doc["schema_version"] != 1 {
        return Err(invalid());
    }
    let job = &jobs["jobs"][intent.task_id];
    let entry = &doc["entries"][key];
    if job["state"] != "submitting"
        || job["submission_id"] != ""
        || job["account"]
            .as_str()
            .is_none_or(|s| !s.eq_ignore_ascii_case(account))
        || job["outbox_key"] != key.as_str()
        || job["outbox_uuid"] != identity.submission_uuid
        || job["head"] != intent.head
        || job["version"] != intent.merge_version
        || job["submit_format"] != intent.submit_format
        || job["updated"]
            .as_f64()
            .is_none_or(|t| !(0.0..=now).contains(&t))
        || entry["action"] != "submit"
        || entry["task_id"] != intent.task_id
        || entry["artifact_sha256"] != identity.artifact_sha256
        || entry["submission_uuid"] != identity.submission_uuid
        || entry["idempotency_key"] != key.as_str()
        || ["head", "version", "submit_format"]
            .iter()
            .any(|k| entry["payload"][*k] != job[*k])
    {
        return Err(invalid());
    }
    let attempts = entry["attempts"].as_u64().ok_or_else(invalid)?;
    let max = entry["max_attempts"].as_u64().ok_or_else(invalid)?;
    let updated = entry["updated_at"].as_f64().ok_or_else(invalid)?;
    let deadline = entry["next_retry_at"].as_f64().ok_or_else(invalid)?;
    let last = entry["history"]
        .as_array()
        .and_then(|h| h.last())
        .ok_or_else(invalid)?;
    if entry["remote_ref"] != ""
        || !(0.0..=now).contains(&updated)
        || !(0.0..=now).contains(&deadline)
        || attempts >= max
        || last["state"] != entry["state"]
        || last["at"].as_f64() != Some(updated)
    {
        return Ok(None);
    }
    match entry["state"].as_str() {
        Some("PENDING") if attempts == 0 && last["reason"] == "enqueued" => {}
        Some("FAILED_RETRYABLE")
            if attempts > 0
                && last["confirmed_absent"] == true
                && last["reason"] == "retryable_failure" => {}
        Some("FAILED_RETRYABLE")
            if attempts == 0
                && last["reason"] == "manual_retry"
                && last["confirmed_absent"] == true => {}
        _ => return Ok(None),
    }
    let count = doc["stats"]["dispatched"]
        .as_u64()
        .and_then(|n| n.checked_add(1))
        .ok_or_else(invalid)?;
    let entry = &mut doc["entries"][key];
    entry["state"] = json!("DISPATCHING");
    entry["attempts"] = json!(attempts + 1);
    entry["updated_at"] = json!(now);
    entry["next_retry_at"] = json!(0.0);
    let history = entry["history"].as_array_mut().ok_or_else(invalid)?;
    history.push(json!({"state":"DISPATCHING","at":now,"reason":"gateway_submit"}));
    history.drain(..history.len().saturating_sub(16));
    doc["stats"]["dispatched"] = json!(count);
    let version=sqlx::query_scalar("UPDATE runtime_settings SET value=$1,version=version+1 WHERE name=$2 AND version=$3 RETURNING version")
       .bind(doc.to_string()).bind(OUTBOX).bind(o).fetch_optional(&mut *tx).await?.ok_or_else(invalid)?;
    tx.commit().await?;
    Ok(Some(version))
}
