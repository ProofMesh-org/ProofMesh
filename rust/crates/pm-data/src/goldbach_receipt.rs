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
    let observed_status = observed.as_ref().map(|o| o.status.clone());
    let result = match observed {
        None => recover(&mut outbox, &mut jobs, key, now),
        Some(o) => reconcile_observation(&mut outbox, &mut jobs, key, now, o),
    }
    .ok_or_else(invalid)?;
    if apply && result == Recovery::Recorded {
        // Official ACCEPTED observation: freeze the contribution snapshot in
        // the same transaction that records the accepted verdict (C1). Upload
        // registration / kernel_verified / rejected never trigger this.
        if let Some(status) = observed_status.as_ref() {
            if status["state"].as_str() == Some("accepted")
                && status["verdict"].as_str() == Some("ACCEPTED")
            {
                let desk = status["desk"].as_str().unwrap_or("goldbach").to_string();
                let _ =
                    freeze_accepted_in_tx(&mut tx, &mut outbox, key, now, status, &desk).await?;
            }
        }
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

/// Transaction-local form of the ACCEPTED freeze: validates the official
/// status, then stages the immutable snapshot and records the accepted
/// evidence on the outbox entry. Returns false when the hook is off or the
/// batch was already frozen.
async fn freeze_accepted_in_tx(
    tx: &mut sqlx::PgConnection,
    outbox: &mut Value,
    key: &str,
    now: f64,
    status: &Value,
    desk: &str,
) -> Result<bool, DataError> {
    use crate::problem_pass::{
        ratio_vector, ProblemPassStaging, StagedProblemPass, HOOK_SWITCH_KEY, STAGING_KEY,
        STAGING_SCHEMA_VERSION_PUB,
    };
    use serde_json::json;

    if !now.is_finite() || now < 0. {
        return Err(DataError::Query("invalid accepted time".into()));
    }
    if status["state"].as_str() != Some("accepted")
        || status["verdict"].as_str() != Some("ACCEPTED")
    {
        return Err(invalid());
    }
    let submission_id = status["submission_id"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 200)
        .ok_or_else(invalid)?;
    let run_id = status["run_id"]
        .as_u64()
        .filter(|v| *v > 0)
        .ok_or_else(invalid)?;
    let gap = status["gap"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 200)
        .ok_or_else(invalid)?;
    let entry = outbox["entries"].get(key).ok_or_else(invalid)?;
    if entry["task_id"].as_str() != Some(gap) {
        return Err(invalid());
    }
    let remote_ref = entry["remote_ref"].as_str().unwrap_or("");
    if !remote_ref.is_empty() && remote_ref != submission_id {
        return Err(invalid());
    }
    let switch: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(HOOK_SWITCH_KEY)
            .fetch_optional(&mut *tx)
            .await?;
    if !switch
        .as_deref()
        .map(crate::problem_pass::parse_problem_pass_switch)
        .unwrap_or(false)
    {
        return Ok(false);
    }
    let staging_row: Option<(String, i64)> =
        sqlx::query_as("SELECT value, version FROM runtime_settings WHERE name=$1 FOR UPDATE")
            .bind(STAGING_KEY)
            .fetch_optional(&mut *tx)
            .await?;
    let mut doc = match &staging_row {
        Some((raw, _)) => {
            let value: Value = serde_json::from_str(raw)
                .map_err(|_| DataError::Decode("invalid problem-pass staging".into()))?;
            ProblemPassStaging::read(&value).ok_or_else(|| {
                DataError::Decode("problem-pass staging row has an unsupported shape".into())
            })?
        }
        None => ProblemPassStaging::empty(),
    };
    // Desk-scoped dedup: two desks can legitimately carry the same
    // submission_id, so a match only counts within this desk.
    if doc.items.iter().any(|item| {
        item.desk.as_deref() == Some(desk)
            && (item.receipt_key == submission_id
                || (item.task_id == gap && item.run_id == Some(run_id)))
    }) {
        return Ok(false);
    }
    // The outbox entry must agree on the desk; a mis-bound entry is refused.
    if let Some(entry_desk) = entry["desk"].as_str() {
        if !entry_desk.is_empty() && entry_desk != desk {
            return Err(invalid());
        }
    }
    // The official accepted status must carry the score to distribute; an
    // absent/null points value must not freeze a stage with total_points=None
    // (which would strand the pass forever).
    let total_points = status["points"]
        .as_f64()
        .filter(|points| points.is_finite() && *points >= 0.)
        .ok_or_else(|| DataError::Query("accepted status has no points".into()))?;
    let balances: Vec<(String, f64)> = sqlx::query_as(
        "SELECT member_id, SUM(points) FROM internal_score_events
          WHERE created_at <= $1 GROUP BY member_id",
    )
    .bind(now)
    .fetch_all(&mut *tx)
    .await?;
    let balances: std::collections::BTreeMap<String, f64> = balances.into_iter().collect();
    doc.schema_version = STAGING_SCHEMA_VERSION_PUB;
    doc.captured_at = now;
    doc.items.push(StagedProblemPass {
        receipt_key: submission_id.to_owned(),
        task_id: gap.to_owned(),
        ratio_vector: ratio_vector(&balances),
        captured_at: now,
        confirmed: false,
        confirmed_points: 0.,
        confirmed_verdict: None,
        confirmed_awards: None,
        desk: Some(desk.to_owned()),
        gap: Some(gap.to_owned()),
        run_id: Some(run_id),
        version: Some(1),
        total_points: Some(total_points),
        reported: false,
        report_attempts: 0,
        report_stuck: false,
        frozen_request_body: None,
        frozen_uid_members: None,
    });
    let payload = serde_json::to_string(&doc)
        .map_err(|_| DataError::Decode("invalid problem-pass staging".into()))?;
    match staging_row {
        Some((_, version)) => {
            if sqlx::query(
                "UPDATE runtime_settings SET value=$2, version=version+1 WHERE name=$1 AND version=$3",
            )
            .bind(STAGING_KEY)
            .bind(&payload)
            .bind(version)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                != 1
            {
                return Err(DataError::Conflict("problem-pass staging changed".into()));
            }
        }
        None => {
            sqlx::query("INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1)")
                .bind(STAGING_KEY)
                .bind(&payload)
                .execute(&mut *tx)
                .await?;
        }
    }
    let entry = &mut outbox["entries"][key];
    entry["remote_status"] = json!("accepted");
    entry["accepted"] = json!({
        "verdict": "ACCEPTED",
        "submission_id": submission_id,
        "run_id": run_id,
        "desk": desk,
        "gap": gap,
        "version": 1,
        "total": total_points,
        "at": now,
    });
    Ok(true)
}

/// Record an officially observed ACCEPTED verdict and freeze the contribution
/// snapshot in the same transaction (review C1/T1). `status` is the official
/// `status --json` document: `state=accepted`, `verdict=ACCEPTED`,
/// `submission_id` (real remote receipt id), `run_id > 0`, `gap` matching the
/// outbox entry's task.
pub async fn record_accepted_status(
    pool: &PgPoolHandle,
    key: &str,
    now: f64,
    status: &Value,
    desk: &str,
) -> Result<bool, DataError> {
    if !now.is_finite() || now < 0. {
        return Err(DataError::Query("invalid accepted time".into()));
    }
    let mut tx = pool.begin_read_write().await?;
    isolate_schema(&mut tx).await?;
    let outbox_row: Option<(String, i64)> =
        sqlx::query_as("SELECT value, version FROM runtime_settings WHERE name=$1 FOR UPDATE")
            .bind(OUTBOX)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((outbox_raw, outbox_version)) = outbox_row else {
        return Err(invalid());
    };
    let mut outbox: Value = serde_json::from_str(&outbox_raw).map_err(|_| invalid())?;
    let staged = freeze_accepted_in_tx(&mut tx, &mut outbox, key, now, status, desk).await?;
    if !staged {
        return Ok(false);
    }
    if sqlx::query(
        "UPDATE runtime_settings SET value=$2, version=version+1 WHERE name=$1 AND version=$3",
    )
    .bind(OUTBOX)
    .bind(outbox.to_string())
    .bind(outbox_version)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        != 1
    {
        return Err(DataError::Conflict("outbox changed".into()));
    }
    tx.commit().await?;
    Ok(true)
}
/// Read-only inputs for the accepted-status poller: outbox doc, jobs doc and
/// whether the problem-pass hook switch is on.
pub async fn accepted_poll_inputs(pool: &PgPoolHandle) -> Result<(Value, Value, bool), DataError> {
    let mut tx = pool.begin_read_only().await?;
    let outbox_raw: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(OUTBOX)
            .fetch_optional(&mut *tx)
            .await?;
    let jobs_raw: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(JOBS)
            .fetch_optional(&mut *tx)
            .await?;
    let hook_raw: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(crate::problem_pass::HOOK_SWITCH_KEY)
            .fetch_optional(&mut *tx)
            .await?;
    tx.commit().await?;
    let outbox = outbox_raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null);
    let jobs = jobs_raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null);
    let hook_on = hook_raw
        .as_deref()
        .map(crate::problem_pass::parse_problem_pass_switch)
        .unwrap_or(false);
    Ok((outbox, jobs, hook_on))
}
