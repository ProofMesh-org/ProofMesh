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
    let mut tx = pool.begin_read_write().await?;
    super::goldbach_receipt::isolate_schema(&mut tx).await?;
    let result = reserve_locked(
        &mut tx,
        intent,
        account,
        expected_jobs,
        expected_outbox,
        now,
        true,
    )
    .await?;
    tx.commit().await?;
    Ok(result)
}

async fn reserve_locked(
    tx: &mut sqlx::PgConnection,
    intent: SubmissionIntent<'_>,
    account: &str,
    expected_jobs: i64,
    expected_outbox: i64,
    now: f64,
    apply: bool,
) -> Result<Option<i64>, DataError> {
    let identity = intent.identity(now)?;
    if expected_jobs < 1 || expected_outbox < 1 || account.trim().is_empty() {
        return Err(invalid());
    }
    let key = &identity.idempotency_key;
    let (jobs, j) = super::goldbach_receipt::load(&mut *tx, "goldbach_gateway_jobs", true).await?;
    let (mut doc, o) = super::goldbach_receipt::load(&mut *tx, OUTBOX, true).await?;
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
    if !apply {
        return Ok(Some(o));
    }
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
    Ok(Some(version))
}

/// Single-schema sender session. Closing rather than returning the connection
/// to the pool releases the session-level advisory lock even on cancellation.
pub struct Sender(sqlx::pool::PoolConnection<sqlx::Postgres>);

#[derive(PartialEq, Eq)]
pub struct PreparedSource {
    pub task: String,
    pub account: String,
    pub head: String,
    pub model: String,
    pub harness: String,
    pub target: String,
    pub source: String,
    pub gap: Value,
    pub attempt: u64,
    version: i32,
    policy_versions: [i64; 4],
    pub claim_branch: Option<String>,
    jobs: i64,
    outbox: i64,
}
impl PreparedSource {
    pub fn key(&self) -> Result<String, DataError> {
        Ok(self.intent(&self.digest()).identity(0.)?.idempotency_key)
    }
    fn digest(&self) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(self.source.as_bytes()))
    }
    fn intent<'a>(&'a self, hash: &'a str) -> SubmissionIntent<'a> {
        SubmissionIntent {
            task_id: &self.task,
            merge_version: self.version,
            head: &self.head,
            submit_format: "source",
            source_sha256: hash,
            kproof_sha256: None,
        }
    }
}
impl Sender {
    pub async fn acquire(pool: &PgPoolHandle) -> Result<Self, DataError> {
        let mut db = pool.pool().acquire().await?;
        db.close_on_drop();
        let locked: bool = sqlx::query_scalar(
            "SELECT pg_try_advisory_lock(hashtext('pm_goldbach_sender'),hashtext(current_schema()))",
        ).fetch_one(&mut *db).await?;
        if !locked {
            return Err(invalid());
        }
        Ok(Self(db))
    }
    /// A first upload requires an independently reconciled claim, with no
    /// previous submit record for this task. The checkout is verified by Host.
    pub async fn first_source(
        &mut self,
        id: &str,
        head: &str,
        model: &str,
        harness: &str,
    ) -> Result<PreparedSource, DataError> {
        use sqlx::Acquire;
        let mut tx = self.0.begin().await?;
        let plan = approved_source(&mut tx, id, Some((head, model, harness))).await?;
        plan.key()?;
        tx.commit().await?;
        Ok(plan)
    }

    /// Create the pending intent and advance the job together. No outbound I/O.
    pub async fn stage(&mut self, p: &PreparedSource, now: f64) -> Result<(), DataError> {
        use crate::goldbach_receipt::load;
        use sqlx::Acquire;
        let mut tx = self.0.begin().await?;
        let fresh =
            approved_source(&mut tx, &p.task, Some((&p.head, &p.model, &p.harness))).await?;
        if fresh != *p {
            return Err(invalid());
        }
        let (mut jobs, j) = load(&mut tx, "goldbach_gateway_jobs", true).await?;
        let (mut doc, o) = load(&mut tx, OUTBOX, true).await?;
        let hash = p.digest();
        let intent = p.intent(&hash);
        let identity = intent.identity(now)?;
        let job = &mut jobs["jobs"][&p.task];
        if job["updated"].as_f64().is_none_or(|at| at > now)
            || !intent.record(&mut doc, &identity, now)?
        {
            return Err(invalid());
        }
        let fields = json!({"dispatch_claim_branch":p.claim_branch,"state":"submitting","version":p.version,"head":p.head,"model":p.model,
            "harness":p.harness,"submit_format":"source","outbox_key":identity.idempotency_key,
            "outbox_uuid":identity.submission_uuid,"updated":now,"failures":0,"previous_id":"",
            "previous_version":0,"previous_format":"source","previous_kproof_sha256":null,
            "kproof_sha256":null,"skipped_version":0,"diagnostic":""});
        job.as_object_mut()
            .ok_or_else(invalid)?
            .extend(fields.as_object().ok_or_else(invalid)?.clone());
        for (name, version, value) in [("goldbach_gateway_jobs", j, jobs), (OUTBOX, o, doc)] {
            let result=sqlx::query("UPDATE runtime_settings SET value=$1,version=version+1 WHERE name=$2 AND version=$3")
                .bind(value.to_string()).bind(name).bind(version).execute(&mut *tx).await?;
            if result.rows_affected() != 1 {
                return Err(invalid());
            }
        }
        tx.commit().await?;
        Ok(())
    }
    /// Double-check the exact source and all settings under locks. No CLI or
    /// checkout access occurs inside this transaction.
    pub async fn prepare(&mut self, id: &str) -> Result<PreparedSource, DataError> {
        use sqlx::Acquire;
        let mut tx = self.0.begin().await?;
        let source = approved_source(&mut tx, id, None).await?;
        let now = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::float8")
            .fetch_one(&mut *tx)
            .await?;
        reserve_locked(
            &mut tx,
            source.intent(&source.digest()),
            &source.account,
            source.jobs,
            source.outbox,
            now,
            false,
        )
        .await?
        .ok_or_else(invalid)?;
        tx.commit().await?;
        Ok(source)
    }
    pub async fn reserve(
        &mut self,
        prepared: &PreparedSource,
        now: f64,
    ) -> Result<Option<i64>, DataError> {
        use sqlx::Acquire;
        let mut tx = self.0.begin().await?;
        let fresh = approved_source(&mut tx, &prepared.task, None).await?;
        if fresh != *prepared {
            return Err(invalid());
        }
        let result = reserve_locked(
            &mut tx,
            fresh.intent(&fresh.digest()),
            &fresh.account,
            fresh.jobs,
            fresh.outbox,
            now,
            true,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }
}
async fn approved_source(
    db: &mut sqlx::PgConnection,
    id: &str,
    first: Option<(&str, &str, &str)>,
) -> Result<PreparedSource, DataError> {
    use crate::{
        goldbach_receipt::{isolate_schema, load},
        goldbach_sync::catalogue_cache::{check_host, frozen_contract},
    };
    isolate_schema(db).await?;
    // Avoid waiting on a writer holding a task while updating settings.
    sqlx::query("SET LOCAL lock_timeout = '500ms'")
        .execute(&mut *db)
        .await?;
    let setting = |v: Value| v.as_str().map(str::to_owned).ok_or_else(invalid);
    let (account, account_version) = load(db, "goldbach_account", true).await?;
    let account = setting(account)?;
    let (mode, mode_version) = load(db, "goldbach_claim_mode", true).await?;
    let mode = setting(mode)?;
    let (format, format_version) = load(db, "goldbach_submit_format", true).await?;
    let format = setting(format)?;
    if !matches!(mode.as_str(), "before_submit" | "on_progress")
        || format != "source"
        || account.trim().is_empty()
    {
        return Err(invalid());
    }
    let (catalogue, catalogue_version) = load(db, "goldbach_gateway_catalogue", true).await?;
    let (jobs, j) = load(db, "goldbach_gateway_jobs", true).await?;
    let o = sqlx::query_scalar("SELECT version FROM runtime_settings WHERE name=$1 FOR UPDATE")
        .bind(OUTBOX)
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(invalid)?;
    let job = &jobs["jobs"][id];
    let entry = &catalogue["catalogue"][id];
    let checked = |s: Option<&str>| {
        s.filter(|s| {
            !s.is_empty()
                && s.len() <= 200
                && !s.starts_with('-')
                && s.bytes().all(|b| b.is_ascii_graphic())
        })
        .map(str::to_owned)
        .ok_or_else(invalid)
    };
    let field = |k: &str| checked(job[k].as_str());
    let root = field("root")?;
    let attempt = match job.get("attempt") {
        None => 0,
        Some(v) => v.as_u64().ok_or_else(invalid)?,
    };
    let (head, model, harness, claim_branch) = if let Some((head, model, harness)) = first {
        use sha2::{Digest, Sha256};
        let scope = format!("attempt-{attempt}:{}", account.to_ascii_lowercase());
        let hash = format!(
            "{:x}",
            Sha256::digest(json!(["claim", id, scope]).to_string())
        );
        let claim_key = format!("claim:{id}:{}", &hash[..32]);
        let (doc, _) = load(db, OUTBOX, true).await?;
        let claim = &doc["entries"][&claim_key];
        if job["state"] != "claimed"
            || job["version"] != 0
            || job["claim_outbox_key"] != claim_key
            || ["head", "outbox_key", "previous_id", "outbox_uuid"]
                .iter()
                .any(|k| job.get(*k).is_some_and(|v| v != ""))
            || job["updated"].as_f64().is_none_or(|v| v < 0.)
            || claim["action"] != "claim"
            || claim["task_id"] != id
            || claim["state"] != "RECONCILED"
            || claim["idempotency_key"] != claim_key
            || claim["attempt_scope"] != scope
            || claim["payload"]["problem"] != "goldbach"
            || claim["payload"]["account"] != job["account"]
            || doc["entries"]
                .as_object()
                .ok_or_else(invalid)?
                .values()
                .any(|v| v["task_id"] == id && v["action"] == "submit")
        {
            return Err(invalid());
        }
        (
            checked(Some(head))?,
            checked(Some(model))?,
            checked(Some(harness))?,
            Some(checked(claim["remote_ref"].as_str())?),
        )
    } else {
        if job["state"] != "submitting" || job["submit_format"] != "source" {
            return Err(invalid());
        }
        (
            field("head")?,
            field("model")?,
            field("harness")?,
            job.get("dispatch_claim_branch")
                .map(|v| checked(v.as_str()))
                .transpose()?,
        )
    };
    if !field("account")?.eq_ignore_ascii_case(&account)
        || job["submission_id"] != ""
        || entry["root"] != root
        || entry["inactive"] != false
        || ["refresh_failed", "claims_only_pause"]
            .iter()
            .any(|k| entry.get(*k).is_some_and(|v| v != false))
        || entry["problem"] != "goldbach"
    {
        return Err(invalid());
    }
    let gap = entry["gap"].clone();
    let contract = frozen_contract(&gap)?;
    use pm_domain::goldbach_sync::ExternalState;
    if contract.task_id != id || !matches!(ExternalState::parse(&gap), Some(ExternalState::Open)) {
        return Err(invalid());
    }
    check_host(db, [(id.to_owned(), (root.clone(), contract))].into()).await?;
    let (version, source): (i32, String) = sqlx::query_as(
        "SELECT merge_version,merged_source FROM tasks
        WHERE task_id=$1 AND dispatch_enabled=1 AND status='PREFLIGHT_PASSED'
          AND octet_length(merged_source) BETWEEN 1 AND 16777216
          AND jsonb_typeof(tags::jsonb)='array' AND NOT (tags::jsonb ? $3)
          AND (SELECT backend='docker' AND ok=1 AND guard_ok=1 AND compiler_checked=1
                 FROM verifications WHERE node_id=$2 AND tier='L2'
                 ORDER BY run_id DESC LIMIT 1 FOR SHARE)",
    )
    .bind(id)
    .bind(&root)
    .bind(pm_domain::CATALOGUE_PAUSE_TAG)
    .fetch_optional(&mut *db)
    .await?
    .ok_or_else(invalid)?;
    let plan = PreparedSource {
        task: id.into(),
        source,
        account,
        head,
        model,
        harness,
        claim_branch,
        target: gap["file"].as_str().ok_or_else(invalid)?.to_owned(),
        gap,
        attempt,
        version,
        policy_versions: [
            account_version,
            mode_version,
            format_version,
            catalogue_version,
        ],
        jobs: j,
        outbox: o,
    };
    if plan.policy_versions.iter().any(|version| *version < 1) {
        return Err(invalid());
    }
    Ok(plan)
}
