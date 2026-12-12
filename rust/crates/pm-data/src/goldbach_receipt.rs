//! Single-writer recovery for the two legacy gateway settings. No outbound I/O.
use crate::{DataError, PgPoolHandle};
use pm_domain::goldbach_receipt::{reconcile_observation, recover, Observation, Recovery};
use serde_json::Value;
use sqlx::PgConnection;

const JOBS: &str = "goldbach_gateway_jobs";
const OUTBOX: &str = "goldbach_outbox";
fn invalid() -> DataError {
    DataError::Conflict("invalid or mismatched gateway receipt".into())
}
pub(super) async fn load(
    db: &mut PgConnection,
    name: &str,
    apply: bool,
) -> Result<(Value, i64), DataError> {
    let (raw, version): (String, i64) = sqlx::query_as(if apply {
        "SELECT value,version FROM runtime_settings WHERE name=$1 FOR UPDATE"
    } else {
        "SELECT value,version FROM runtime_settings WHERE name=$1"
    })
    .bind(name)
    .fetch_optional(db)
    .await?
    .ok_or_else(invalid)?;
    Ok((serde_json::from_str(&raw).map_err(|_| invalid())?, version))
}
/// Call only with the legacy gateway stopped. Lock in lexical order, then
/// write the job and reconcile its outbox entry in the same transaction.
pub async fn recover_local(
    pool: &PgPoolHandle,
    key: &str,
    now: f64,
) -> Result<Recovery, DataError> {
    reconcile(pool, key, now, None).await
}

/// Accept observations gathered before taking any database locks. An absent
/// observation never authorizes dispatch and cannot resolve an ambiguous upload.
pub async fn reconcile(
    pool: &PgPoolHandle,
    key: &str,
    now: f64,
    observed: Option<Observation<'_>>,
) -> Result<Recovery, DataError> {
    evaluate(pool, key, now, observed, true, None).await
}

/// Simulate the identical checks on an immutable snapshot, with no row locks.
pub async fn preview(
    pool: &PgPoolHandle,
    key: &str,
    now: f64,
    observed: Option<Observation<'_>>,
) -> Result<Recovery, DataError> {
    evaluate(pool, key, now, observed, false, None).await
}

/// Version pair pinned before a read-only tool call. Never hold a lock across it.
pub struct PendingObservation {
    key: String,
    versions: (i64, i64),
}
impl PendingObservation {
    pub async fn start(
        pool: &PgPoolHandle,
        key: &str,
        now: f64,
    ) -> Result<Option<Self>, DataError> {
        let mut tx = pool.begin_read_only().await?;
        isolate_schema(&mut tx).await?;
        let (mut jobs, j) = load(&mut tx, JOBS, false).await?;
        let (mut outbox, o) = load(&mut tx, OUTBOX, false).await?;
        tx.commit().await?;
        let result = recover(&mut outbox, &mut jobs, key, now).ok_or_else(invalid)?;
        if matches!(result, Recovery::Recorded | Recovery::AlreadyRecorded)
            || outbox["entries"][key]["state"] == "PENDING"
        {
            return Ok(None);
        }
        Ok(Some(Self {
            key: key.to_owned(),
            versions: (j, o),
        }))
    }
    pub async fn finish(
        self,
        pool: &PgPoolHandle,
        now: f64,
        observed: Observation<'_>,
        apply: bool,
    ) -> Result<Recovery, DataError> {
        evaluate(
            pool,
            &self.key,
            now,
            Some(observed),
            apply,
            Some(self.versions),
        )
        .await
    }
}

async fn evaluate(
    pool: &PgPoolHandle,
    key: &str,
    now: f64,
    observed: Option<Observation<'_>>,
    apply: bool,
    versions: Option<(i64, i64)>,
) -> Result<Recovery, DataError> {
    let mut tx = if apply {
        pool.begin_read_write().await?
    } else {
        pool.begin_read_only().await?
    };
    isolate_schema(&mut tx).await?;
    let (mut jobs, j) = load(&mut tx, JOBS, apply).await?;
    let (mut outbox, o) = load(&mut tx, OUTBOX, apply).await?;
    if versions.is_some_and(|expected| expected != (j, o)) {
        return Err(invalid());
    }
    let before = jobs.clone();
    let result = match observed {
        None => recover(&mut outbox, &mut jobs, key, now),
        Some(o) => reconcile_observation(&mut outbox, &mut jobs, key, now, o),
    }
    .ok_or_else(invalid)?;
    if apply && result == Recovery::Recorded {
        for (name, doc) in [(JOBS, &jobs), (OUTBOX, &outbox)] {
            if name == JOBS && *doc == before {
                continue;
            }
            if sqlx::query("UPDATE runtime_settings SET value=$2,version=version+1 WHERE name=$1")
                .bind(name)
                .bind(doc.to_string())
                .execute(&mut *tx)
                .await?
                .rows_affected()
                != 1
            {
                return Err(invalid());
            }
        }
    }
    tx.commit().await?;
    Ok(result)
}

pub(super) async fn isolate_schema(db: &mut PgConnection) -> Result<(), DataError> {
    // A configured but unmigrated schema must not fall through to public.
    sqlx::query(
        "SELECT pg_catalog.set_config('search_path',pg_catalog.quote_ident(current_schema()),true)",
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Persist a known non-registration against the exact outbox version observed
/// for this attempt. Never increment counters or reschedule on an ambiguous result.
pub async fn record_failure(
    pool: &PgPoolHandle,
    key: &str,
    expected_version: i64,
    now: f64,
    failure: pm_domain::goldbach_retry::Failure,
    policy: pm_domain::goldbach_retry::Backoff,
    sample: f64,
) -> Result<pm_domain::goldbach_retry::Decision, DataError> {
    use pm_domain::goldbach_retry::{self, Decision};
    update_outbox(pool, expected_version, None, |doc| {
        let outcome = goldbach_retry::record_failure(doc, key, now, failure, policy, sample)?;
        let changed = outcome != Decision::AwaitEvidence;
        Some((outcome, changed))
    })
    .await
}

/// Reset only the local budget of a confirmed dead letter while senders are
/// stopped. The operator must resolve uncertain receipts before reopening.
/// This operation neither resumes the gateway job nor dispatches a request.
pub async fn reopen_for_manual_retry(
    pool: &PgPoolHandle,
    key: &str,
    expected_version: i64,
    now: f64,
) -> Result<bool, DataError> {
    update_outbox(pool, expected_version, Some((key, now)), |doc| {
        let changed = pm_domain::goldbach_retry::reopen_for_manual_retry(doc, key, now)?;
        Some((changed, changed))
    })
    .await
}

async fn update_outbox<T>(
    pool: &PgPoolHandle,
    expected_version: i64,
    reopening: Option<(&str, f64)>,
    change: impl FnOnce(&mut Value) -> Option<(T, bool)>,
) -> Result<T, DataError> {
    let mut tx = pool.begin_read_write().await?;
    isolate_schema(&mut tx).await?;
    // Always take the jobs lock before the outbox lock, as in reconcile().
    let jobs = if reopening.is_some() {
        Some(load(&mut tx, JOBS, true).await?.0)
    } else {
        None
    };
    let raw: String = sqlx::query_scalar(
        "SELECT value FROM runtime_settings WHERE name=$1 AND version=$2 FOR UPDATE",
    )
    .bind(OUTBOX)
    .bind(expected_version)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(invalid)?;
    let mut doc: Value = serde_json::from_str(&raw).map_err(|_| invalid())?;
    let (outcome, changed) = change(&mut doc).ok_or_else(invalid)?;
    if let (true, Some((key, now)), Some(jobs)) = (changed, reopening, jobs) {
        let entry = &doc["entries"][key];
        let job = &jobs["jobs"][entry["task_id"].as_str().ok_or_else(invalid)?];
        let payload = &entry["payload"];
        if !(job["state"] == "submitting"
            || (job["state"] == "blocked" && job["resume_state"] == "submitting"))
            || job["submission_id"] != ""
            || job["outbox_key"] != key
            || job["outbox_uuid"] != entry["submission_uuid"]
            || job["updated"]
                .as_f64()
                .is_none_or(|at| !(0.0..=now).contains(&at))
            || job["head"].as_str().is_none_or(|s| s.trim().is_empty())
            || job["version"].as_u64().is_none()
            || !matches!(job["submit_format"].as_str(), Some("source" | "kproof"))
            || ["head", "version", "submit_format"]
                .iter()
                .any(|field| job[*field] != payload[*field])
        {
            return Err(invalid());
        }
    }
    if changed
        && sqlx::query(
            "UPDATE runtime_settings SET value=$1,version=version+1 WHERE name=$2 AND version=$3",
        )
        .bind(doc.to_string())
        .bind(OUTBOX)
        .bind(expected_version)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            != 1
    {
        return Err(invalid());
    }
    tx.commit().await?;
    Ok(outcome)
}
