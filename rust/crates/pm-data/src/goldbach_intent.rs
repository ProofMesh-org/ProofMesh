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
