use super::*;
use async_trait::async_trait;
use serde_json::Value;
use sqlx::Row;
use std::collections::HashSet;

#[async_trait]
pub trait ClusterRepository: Send + Sync {
    async fn health_check(&self) -> Result<(), DataError>;
    async fn maintenance(&self) -> Result<MaintenanceState, DataError>;
    async fn schedule_policy(&self, now: f64) -> Result<SchedulePolicyRecord, DataError>;
    async fn notice_feed(
        &self,
        now: f64,
        query: &NoticeFeedQuery,
    ) -> Result<Vec<SiteNoticeRecord>, DataError>;
    async fn notice_feed_with_schedule(
        &self,
        now: f64,
        query: &NoticeFeedQuery,
    ) -> Result<(Vec<SiteNoticeRecord>, SchedulePolicyRecord), DataError> {
        let entries = self.notice_feed(now, query).await?;
        let state = self.schedule_policy(now).await?;
        Ok((entries, state))
    }
    async fn cluster_live_snapshot(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError>;
    async fn online_projection(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_with_details(now, online_window_seconds, false, false)
            .await
    }
    async fn live_projection(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.live_projection_with_details(now, online_window_seconds, private, true)
            .await
    }
    async fn live_projection_with_details(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
        task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError>;

    /// Dispatch queue projection (#416 E): tasks eligible for dispatch under
    /// one verifier backend, with the gateway markers the retired
    /// `_dispatch_candidates` loop read from task_notes.
    async fn dispatch_tasks(&self, backend: &str) -> Result<Vec<DispatchTaskRow>, DataError>;

    /// One task's nodes for the queue preview: expired, unreclaimed leases
    /// read as OPEN (retired READ_NODE_STATUS semantics).
    async fn dispatch_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<DispatchNodeRow>, DataError>;

    /// Counterexample families on open nodes (retired `failed` map): the
    /// negative-cache families that make a node less attractive to re-claim.
    async fn negative_cache_families(
        &self,
        task_id: &str,
    ) -> Result<Vec<(String, String)>, DataError>;

    /// Retired `_higher_tier_skeleton_holes`: the submit_skeleton receipts of
    /// the earliest decomposing session per node, carrying the hole list and
    /// the author tier snapshot (NULL on legacy receipts).
    async fn skeleton_holes(&self, task_id: &str) -> Result<Vec<SkeletonHoleReceipt>, DataError>;
}

#[async_trait]
impl ClusterRepository for PgRepositories {
    async fn health_check(&self) -> Result<(), DataError> {
        self.pool.health_check().await
    }
    async fn maintenance(&self) -> Result<MaintenanceState, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = maintenance(&mut tx).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn schedule_policy(&self, now: f64) -> Result<SchedulePolicyRecord, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = policy(&mut tx, now).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn notice_feed(
        &self,
        now: f64,
        query: &NoticeFeedQuery,
    ) -> Result<Vec<SiteNoticeRecord>, DataError> {
        Ok(self.notice_feed_with_schedule(now, query).await?.0)
    }
    async fn notice_feed_with_schedule(
        &self,
        now: f64,
        query: &NoticeFeedQuery,
    ) -> Result<(Vec<SiteNoticeRecord>, SchedulePolicyRecord), DataError> {
        let mut tx = if query.audience == "agent"
            && query.member.as_deref().is_some_and(|id| !id.is_empty())
        {
            self.pool.begin_read_write().await?
        } else {
            self.pool.begin_read_only().await?
        };
        let page = notice_page(&mut tx, now, query).await?;
        tx.commit().await?;
        Ok(page)
    }
    async fn cluster_live_snapshot(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = snapshot(&mut tx, now, online_window_seconds, &self.live_cache).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn online_projection(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let mut raw = presence(&mut tx, now, online_window_seconds, &self.live_cache).await?;
        raw.capacity.host = super::capacity::host(&mut tx).await?;
        tx.commit().await?;
        Ok(raw)
    }
    async fn live_projection_with_details(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
        task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let mut value = snapshot(&mut tx, now, online_window_seconds, &self.live_cache).await?;
        value.telemetry = super::telemetry::load(&mut tx).await?;
        if private {
            value.recent_notes = super::telemetry::notes(&mut tx).await?;
        }
        value.capacity = super::capacity::fetch(&mut tx, now, private).await?;
        value.contributions =
            super::contribution::load(&mut tx, &self.live_cache.node_lines).await?;
        if task_details {
            (value.task_nodes, value.task_failures) =
                tasks::live_details(&mut tx, now, &value.tasks, private).await?;
        }
        tx.commit().await?;
        Ok(value)
    }

    async fn dispatch_tasks(&self, backend: &str) -> Result<Vec<DispatchTaskRow>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows =
            list::<DispatchTaskRow>(&mut tx, sqlx::query(DISPATCH_TASKS).bind(backend)).await?;
        tx.commit().await?;
        Ok(rows)
    }

    async fn dispatch_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<DispatchNodeRow>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows =
            list::<DispatchNodeRow>(&mut tx, sqlx::query(DISPATCH_NODES).bind(now).bind(task_id))
                .await?;
        tx.commit().await?;
        Ok(rows)
    }

    async fn negative_cache_families(
        &self,
        task_id: &str,
    ) -> Result<Vec<(String, String)>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows = sqlx::query(CACHE_FAMILIES)
            .bind(task_id)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        rows.iter()
            .map(|row| Ok((row.try_get("node_id")?, row.try_get("model_family")?)))
            .collect()
    }

    async fn skeleton_holes(&self, task_id: &str) -> Result<Vec<SkeletonHoleReceipt>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows =
            list::<SkeletonHoleReceipt>(&mut tx, sqlx::query(SKELETON_HOLES).bind(task_id)).await?;
        tx.commit().await?;
        Ok(rows)
    }
}

async fn maintenance(db: &mut PgConnection) -> Result<MaintenanceState, DataError> {
    Ok(optional(
        db,
        sqlx::query("SELECT enabled,updated_at FROM host_maintenance WHERE singleton=1"),
    )
    .await?
    .unwrap_or_default())
}
async fn policy(db: &mut PgConnection, now: f64) -> Result<SchedulePolicyRecord, DataError> {
    // Select the latest started generation first. Expiry resumes normal scheduling
    // without reviving an older pause or focus generation.
    let latest = optional(db, sqlx::query(LATEST_GENERATION).bind(now)).await?;
    Ok(schedule(latest.as_ref(), now))
}

/// Only record notices that this authenticated recipient actually receives.
/// The initial delivery and any later acknowledgement survive retries.
pub(super) async fn notice_page(
    db: &mut PgConnection,
    now: f64,
    query: &NoticeFeedQuery,
) -> Result<(Vec<SiteNoticeRecord>, SchedulePolicyRecord), DataError> {
    let state = policy(db, now).await?;
    let sql = if query.latest {
        NOTICE_FEED_DESC
    } else {
        NOTICE_FEED_ASC
    };
    let limit: i64 = if query.unread_only && query.latest {
        8
    } else {
        100
    };
    let rows = sqlx::query(sql)
        .bind(query.after_id)
        .bind(&query.audience)
        .bind(state.generation)
        .bind(&state.mode)
        .bind(now)
        .bind(query.public_only)
        .bind(query.unread_only)
        .bind(&query.member)
        .bind(limit)
        .fetch_all(&mut *db)
        .await?;
    let record_member = (query.audience == "agent")
        .then(|| query.member.as_deref().filter(|id| !id.is_empty()))
        .flatten();
    let mut entries = Vec::with_capacity(rows.len());
    let mut undelivered = Vec::new();
    for row in &rows {
        let entry = SiteNoticeRecord::decode(row)?;
        if record_member.is_some() && !row.try_get::<bool, _>("delivered")? {
            undelivered.push(entry.id);
        }
        entries.push(entry);
    }
    if let Some(member) = record_member {
        if !undelivered.is_empty() {
            sqlx::query(
                "INSERT INTO global_receipts (notice_id, member, delivered_at)
                 SELECT id, $2, $3 FROM unnest($1::bigint[]) AS notices(id)
                 ORDER BY id ON CONFLICT (notice_id, member) DO NOTHING",
            )
            .bind(undelivered)
            .bind(member)
            .bind(now)
            .execute(&mut *db)
            .await?;
        }
    }
    Ok((entries, state))
}

async fn snapshot(
    db: &mut PgConnection,
    now: f64,
    window: f64,
    cache: &LiveReadCache,
) -> Result<ClusterLiveRaw, DataError> {
    Ok(ClusterLiveRaw {
        usage: usage(db, now).await?,
        maintenance: maintenance(db).await?,
        schedule: policy(db, now).await?,
        tasks: tasks::summaries(db, now, &TaskListFilter::default()).await?,
        totals: ClusterTotalsRecord::decode(&sqlx::query(TOTALS).fetch_one(&mut *db).await?)?,
        recent_verifications: list(db, sqlx::query(RECENT_VERIFICATIONS)).await?,
        recent_completions: list(db, sqlx::query(RECENT_COMPLETIONS)).await?,
        ..presence(db, now, window, cache).await?
    })
}

async fn presence(
    db: &mut PgConnection,
    now: f64,
    window: f64,
    cache: &LiveReadCache,
) -> Result<ClusterLiveRaw, DataError> {
    let researchers = sqlx::query_scalar(ACTIVE_RESEARCHERS)
        .bind(now)
        .fetch_all(&mut *db)
        .await?;
    Ok(ClusterLiveRaw {
        researchers,
        presence: list(db, sqlx::query(PRESENCE).bind(now - window)).await?,
        active_leases: list(db, sqlx::query(ACTIVE_LEASES).bind(now)).await?,
        verifiers: load_verifiers(db, &cache.verifier_caps).await?,
        ..Default::default()
    })
}

const VERIFIER_CAP_FETCH_CHUNK: usize = 64;

struct VerifierCapMiss {
    index: usize,
    worker_id: String,
    ctid: String,
    xmin: String,
    bytes: i64,
}

async fn load_verifiers(
    db: &mut PgConnection,
    cap_cache: &Mutex<HashMap<String, CachedRow<String>>>,
) -> Result<Vec<VerifierWorkerRecord>, DataError> {
    let raw_rows = sqlx::query(VERIFIERS_META).fetch_all(&mut *db).await?;
    let mut verifiers = Vec::with_capacity(raw_rows.len());
    let mut misses = Vec::new();
    {
        let guard = cap_cache.lock().unwrap_or_else(|e| e.into_inner());
        for row in raw_rows {
            let mut record = VerifierWorkerRecord::decode(&row)?;
            let cap_bytes: i64 = row.try_get("cap_bytes")?;
            if cap_bytes > 0 {
                let ctid: String = row.try_get("row_ctid")?;
                let xmin: String = row.try_get("row_xmin")?;
                match guard.get(&record.worker_id) {
                    Some(hit) if hit.matches(&ctid, &xmin, cap_bytes) => {
                        record.capabilities_json = hit.value.clone();
                    }
                    _ => {
                        misses.push(VerifierCapMiss {
                            index: verifiers.len(),
                            worker_id: record.worker_id.clone(),
                            ctid,
                            xmin,
                            bytes: cap_bytes,
                        });
                    }
                }
            }
            verifiers.push(record);
        }
    }
    let mut updates = Vec::with_capacity(misses.len());
    for chunk in misses.chunks(VERIFIER_CAP_FETCH_CHUNK) {
        let ids: Vec<String> = chunk.iter().map(|m| m.worker_id.clone()).collect();
        let fetched = sqlx::query(
            "SELECT worker_id, capabilities FROM verifier_workers WHERE worker_id = ANY($1::text[])",
        )
        .bind(&ids)
        .fetch_all(&mut *db)
        .await?;
        let mut by_id = HashMap::with_capacity(fetched.len());
        for row in fetched {
            let id: String = row.try_get("worker_id")?;
            let caps: String = row.try_get("capabilities")?;
            by_id.insert(id, caps);
        }
        for miss in chunk {
            let compact = by_id
                .remove(&miss.worker_id)
                .map(compact_live_capabilities)
                .unwrap_or_default();
            verifiers[miss.index].capabilities_json = compact.clone();
            updates.push((
                miss.worker_id.clone(),
                CachedRow {
                    ctid: miss.ctid.clone(),
                    xmin: miss.xmin.clone(),
                    bytes: miss.bytes,
                    value: compact,
                },
            ));
        }
    }
    {
        let mut guard = cap_cache.lock().unwrap_or_else(|e| e.into_inner());
        for (id, entry) in updates {
            guard.insert(id, entry);
        }
        if guard.len() > verifiers.len() {
            let live_ids: HashSet<&str> = verifiers.iter().map(|v| v.worker_id.as_str()).collect();
            guard.retain(|id, _| live_ids.contains(id.as_str()));
        }
    }
    Ok(verifiers)
}

fn compact_live_capabilities(raw: String) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(&raw) else {
        return raw;
    };
    let Some(obj) = value.as_object_mut() else {
        return raw;
    };
    let has_heavy = [
        "modules",
        "l2_modules",
        "module_builds",
        "l2_module_builds",
        LIVE_MODULE_COUNT_KEY,
        LIVE_L2_MODULE_COUNT_KEY,
    ]
    .into_iter()
    .any(|key| obj.contains_key(key));
    if !has_heavy {
        return raw;
    }
    obj.remove(LIVE_MODULE_COUNT_KEY);
    obj.remove(LIVE_L2_MODULE_COUNT_KEY);
    obj.remove("module_builds");
    obj.remove("l2_module_builds");
    for (field, count_key) in [
        ("modules", LIVE_MODULE_COUNT_KEY),
        ("l2_modules", LIVE_L2_MODULE_COUNT_KEY),
    ] {
        let count = obj.get(field).and_then(Value::as_array).map(Vec::len);
        if let Some(len) = count {
            obj.remove(field);
            obj.insert(count_key.to_owned(), Value::from(len));
        }
    }
    serde_json::to_string(&value).unwrap_or(raw)
}

async fn usage(db: &mut PgConnection, now: f64) -> Result<LiveUsage, DataError> {
    use sqlx::Row;
    let tokens = sqlx::query(
        "SELECT COALESCE(sum(reported_total_tokens),0)::text AS proof,
        COALESCE(sum(reported_input_tokens),0)::text AS input,
        COALESCE(sum(reported_output_tokens),0)::text AS output,
        (SELECT COALESCE(sum(tokens_used),0)::text FROM exploration_events WHERE kind IN
         ('conjecture','observation','question','checkpoint','blocked','complete','handoff',
          'claimed','candidate','draft_check','lean_verified')) AS exploration,
        (SELECT count(*) FROM task_notes) AS notes FROM contribution_sessions",
    )
    .fetch_one(&mut *db)
    .await?;
    let mut result = LiveUsage {
        proof_tokens: rows::token_count(&tokens, "proof")?,
        exploration_tokens: rows::token_count(&tokens, "exploration")?,
        input_tokens: rows::token_count(&tokens, "input")?,
        output_tokens: rows::token_count(&tokens, "output")?,
        notes_count: tokens.try_get("notes")?,
        ..Default::default()
    };
    let queues = sqlx::query("SELECT CASE WHEN status='FAILED' THEN CASE execution_class
          WHEN 'ENV_FAULT' THEN 'FAILED_ENV' WHEN 'RESOURCE_LIMIT' THEN 'FAILED_RESOURCE'
          WHEN 'TRANSPORT' THEN 'FAILED_TRANSPORT' ELSE status END ELSE status END AS bucket,
          count(*) AS count, min(created_at) FILTER (WHERE status='QUEUED' AND created_at <= $1) AS oldest
          FROM verification_jobs GROUP BY bucket").bind(now).fetch_all(db).await?;
    for row in queues {
        let bucket: String = row.try_get("bucket")?;
        if bucket == "QUEUED" {
            result.oldest_queued_at = row.try_get("oldest")?;
        }
        result.job_counts.insert(bucket, row.try_get("count")?);
    }
    Ok(result)
}

const NOTICE_FEED_DESC: &str = "
SELECT n.id, n.publisher, n.request_key, n.audience, n.body, n.level, n.public, n.action,
       n.task_id, n.created_at, n.starts_at, n.expires_at, n.deadline,
       (
           $2 = 'agent'
           AND COALESCE($8, '') <> ''
           AND EXISTS (
               SELECT 1 FROM global_receipts r
               WHERE r.notice_id = n.id
                 AND r.member = $8
           )
       ) AS delivered
FROM global_notices n
WHERE n.id > $1
  AND n.audience = $2
  AND n.revoked_at IS NULL
  AND (
      n.action = 'inform'
      OR (n.id = $3 AND n.action = $4)
      OR (n.id > $3 AND n.starts_at > $5)
  )
  AND (n.audience = 'agent' OR n.starts_at <= $5)
  AND (n.expires_at IS NULL OR n.expires_at > $5)
  AND (NOT $6 OR n.public != 0)
  AND (
      NOT $7
      OR NOT EXISTS (
          SELECT 1 FROM global_receipts r
          WHERE r.notice_id = n.id
            AND r.member = $8
            AND r.acknowledged_at IS NOT NULL
      )
  )
ORDER BY n.id DESC
LIMIT $9";

const NOTICE_FEED_ASC: &str = "
SELECT n.id, n.publisher, n.request_key, n.audience, n.body, n.level, n.public, n.action,
       n.task_id, n.created_at, n.starts_at, n.expires_at, n.deadline,
       (
           $2 = 'agent'
           AND COALESCE($8, '') <> ''
           AND EXISTS (
               SELECT 1 FROM global_receipts r
               WHERE r.notice_id = n.id
                 AND r.member = $8
           )
       ) AS delivered
FROM global_notices n
WHERE n.id > $1
  AND n.audience = $2
  AND n.revoked_at IS NULL
  AND (
      n.action = 'inform'
      OR (n.id = $3 AND n.action = $4)
      OR (n.id > $3 AND n.starts_at > $5)
  )
  AND (n.audience = 'agent' OR n.starts_at <= $5)
  AND (n.expires_at IS NULL OR n.expires_at > $5)
  AND (NOT $6 OR n.public != 0)
  AND (
      NOT $7
      OR NOT EXISTS (
          SELECT 1 FROM global_receipts r
          WHERE r.notice_id = n.id
            AND r.member = $8
            AND r.acknowledged_at IS NOT NULL
      )
  )
ORDER BY n.id ASC
LIMIT $9";

const LATEST_GENERATION: &str = "
SELECT id, publisher, request_key, audience, body, level, public, action, task_id, created_at,
    starts_at, expires_at, deadline
FROM global_notices
WHERE action != 'inform' AND revoked_at IS NULL AND starts_at <= $1
ORDER BY id DESC
LIMIT 1";

const TOTALS: &str = "
SELECT (SELECT count(merged_source) FROM tasks) AS tasks_merged,
       count(*) AS verification_runs,
       coalesce(sum(ok), 0)::bigint AS verification_runs_passed,
       coalesce(sum(duration_ms::float8), 0) AS verification_ms_total,
       (SELECT coalesce(sum(active_seconds), 0) FROM contribution_sessions) AS active_seconds_total
FROM verifications";

// Dispatch queue projection (#416 E): the retired `_dispatch_candidates`
// task loop — ACTIVE, dispatch-enabled, one backend, gateway-focus pause and
// catalogue state handled by the caller via tags. The gateway markers are the
// retired exploration.GATEWAY_TASK / GATEWAY_PAUSED task_notes EXISTS checks.
const DISPATCH_TASKS: &str = "
SELECT t.task_id, t.module_name, t.owner_planner, t.priority, t.tags,
    t.overlay_pins, t.trusted_module_versions,
    EXISTS (SELECT 1 FROM task_notes origin WHERE origin.task_id = t.task_id
            AND origin.author_role = 'host' AND origin.kind = 'goldbach_created') AS gateway_created
FROM tasks t
WHERE t.status = 'ACTIVE' AND t.dispatch_enabled = 1 AND t.backend = $1
  AND NOT EXISTS (SELECT 1 FROM task_notes pause WHERE pause.task_id = t.task_id
                  AND pause.author_role = 'host' AND pause.kind = 'goldbach_focus_paused')
ORDER BY t.task_id";

// Queue-preview node rows: an expired, unreclaimed lease reads as OPEN
// (retired READ_NODE_STATUS), and has_assembly_body mirrors the retired
// ASSEMBLY_BODY CASE (verified body / glue proof presence).
const DISPATCH_NODES: &str = "
SELECT n.seq, n.node_id, n.parent_node_id,
    CASE WHEN n.status = 'LEASED' AND n.lease_expires_at <= $1 THEN 'OPEN' ELSE n.status END AS status,
    n.imports, n.lease_expires_at, n.depends_on,
    CASE n.status WHEN 'VERIFIED' THEN CASE WHEN length(n.verified_body) > 0 THEN 1 ELSE 0 END
         WHEN 'DECOMPOSED' THEN CASE WHEN length(n.glue_proof) > 0 THEN 1 ELSE 0 END
         ELSE 0 END AS has_assembly_body,
    n.first_false_family, n.first_false_version, n.difficulty, n.min_tier, n.preferred_tier,
    n.version, n.dispatch_paused, n.draft_checkpoint IS NOT NULL AS has_checkpoint,
    ARRAY(SELECT e.child_id FROM node_edges e
          JOIN nodes c ON c.task_id=e.task_id AND c.node_id=e.child_id
          WHERE e.task_id=n.task_id AND e.parent_id=n.node_id AND c.status!='PRUNED'
          ORDER BY e.seq) AS shared_children
FROM nodes n
WHERE n.task_id = $2 AND n.status != 'PRUNED'
ORDER BY n.seq";

// Retired `failed` map: counterexample families recorded against the node's
// current version, without a counterexample receipt (count_counterexample IS
// NULL), on open nodes only.
const CACHE_FAMILIES: &str = "
SELECT n.node_id, c.model_family
FROM negative_cache c JOIN nodes n ON n.node_id = c.node_id AND n.version = c.version
WHERE n.task_id = $1 AND n.status = 'OPEN' AND c.count_counterexample IS NULL";

// Retired `_higher_tier_skeleton_holes`: one receipt per (node, lease epoch)
// — the submit_skeleton receipt of the earliest decomposing session — with
// the hole list and author tier read out of the receipt JSON.
const SKELETON_HOLES: &str = "
SELECT coalesce(r.result_json::jsonb -> 'holes', '[]'::jsonb) AS holes,
       r.result_json::jsonb ->> 'author_tier' AS author_tier,
       s.model_id, s.member_key
FROM contribution_sessions s
JOIN submission_receipts r
  ON r.operation = 'submit_skeleton' AND r.member_id = s.member_key
 AND r.agent_id = s.agent_id AND r.node_id = s.node_id
 AND r.lease_epoch = s.lease_epoch
WHERE s.task_id = $1 AND s.outcome = 'DECOMPOSED' AND s.session_id = (
    SELECT min(original.session_id) FROM contribution_sessions original
    WHERE original.node_id = s.node_id AND original.lease_epoch = s.lease_epoch)";

const PRESENCE: &str = "
SELECT member_key, role, roles, harness, model_id, last_seen_at, last_action
FROM member_presence
WHERE last_seen_at >= $1
ORDER BY member_key";

const ACTIVE_LEASES: &str = "
SELECT n.node_id, n.task_id, n.claimed_by, n.model_id, n.model_family, n.harness,
    n.lease_expires_at, n.lease_epoch, s.member_key,
    coalesce(p.last_seen_at, s.last_activity_at) AS last_seen_at,
    coalesce(p.last_action, 'claim_node') AS last_action
FROM nodes n
LEFT JOIN contribution_sessions s ON s.node_id = n.node_id AND s.lease_epoch = n.lease_epoch
    AND s.outcome = 'ACTIVE'
LEFT JOIN member_presence p ON p.member_key = s.member_key
WHERE n.status = 'LEASED' AND n.lease_expires_at > $1
ORDER BY n.node_id";

const VERIFIERS_META: &str = "
SELECT worker_id, trusted, member_id, backend, worker_version, max_concurrency, active_jobs,
    ''::text AS capabilities_json, last_heartbeat_at, memory_tier, available_memory_bytes,
    hardware, hardware_at,
    jobs_completed, jobs_failed, jobs_failed_env, jobs_failed_resource, jobs_failed_transport,
    total_compile_ms, cooldown_until, manual_cooldown_until,
    ctid::text AS row_ctid, xmin::text AS row_xmin,
    octet_length(coalesce(capabilities, ''))::bigint AS cap_bytes
FROM verifier_workers
ORDER BY worker_id";

const RECENT_VERIFICATIONS: &str = "
SELECT v.run_id, v.node_id, n.task_id, v.tier, v.backend, v.ok, v.guard_ok, v.duration_ms,
    v.peak_rss_mb, v.lean_error_digest, v.verifiable_fact
FROM verifications v JOIN nodes n USING(node_id)
ORDER BY v.run_id DESC
LIMIT 12";

const RECENT_COMPLETIONS: &str = "
SELECT node_id, task_id, member_key, outcome, model_id, harness, ended_at, active_seconds,
    reported_total_tokens::text AS reported_total_tokens
FROM contribution_sessions
WHERE outcome IN ('VERIFIED','DECOMPOSED')
ORDER BY ended_at DESC, session_id DESC
LIMIT 10";

// Mirrors exploration.ACTIVE_LEASES, including invalidated candidate ancestry.
const ACTIVE_RESEARCHERS: &str = "SELECT DISTINCT w.operator  FROM explorations w JOIN nodes n ON n.node_id=w.node_id
    JOIN tasks t ON t.task_id=w.task_id
    WHERE w.status='LEASED' AND CASE WHEN w.expires_at IS NULL THEN NULL ELSE LEAST(w.expires_at, COALESCE(CASE WHEN w.operations!='[]' THEN w.created_at+60*w.minutes END, w.expires_at)) END>$1 AND COALESCE(CASE WHEN w.epoch>0 AND w.status IN ('OPEN','LEASED','CANDIDATE','BUDGET_EXHAUSTED')
    THEN (SELECT CASE WHEN NOT (NOT EXISTS (SELECT 1 FROM pm_json_each(e.candidate,'$.ancestor_versions') frozen
    LEFT JOIN nodes actual ON actual.node_id=frozen.key
    WHERE actual.version::text IS DISTINCT FROM frozen.value OR actual.status IN ('VERIFIED','PRUNED'))
    AND NOT EXISTS (SELECT 1 FROM nodes child
        WHERE child.parent_node_id=pm_json_text(e.candidate,'$.target_node_id') AND child.status!='PRUNED'
        AND child.node_id NOT IN (SELECT value FROM pm_json_each(e.candidate,'$.keep_children') WHERE value IS NOT NULL))) THEN 'SUPERSEDED'
    WHEN (w.status IN ('CANDIDATE','OPEN','BUDGET_EXHAUSTED')
    OR (w.status='LEASED' AND CASE WHEN w.expires_at IS NULL THEN NULL ELSE LEAST(w.expires_at, COALESCE(CASE WHEN w.operations!='[]' THEN w.created_at+60*w.minutes END, w.expires_at)) END<=$1)) THEN 'CANDIDATE' ELSE w.status END
    FROM exploration_events e WHERE e.work_id=w.work_id AND e.epoch=w.epoch AND e.kind='candidate' AND e.event_id=(
    SELECT MAX(v.event_id) FROM exploration_events v WHERE v.work_id=e.work_id AND v.kind='candidate')
    AND NOT EXISTS (SELECT 1 FROM exploration_events r WHERE r.work_id=e.work_id
        AND r.source_event=e.event_id AND r.kind IN ('candidate_returned','candidate_rejected','adopted'))) END, CASE
    WHEN w.status IN ('OPEN','LEASED','BUDGET_EXHAUSTED') AND w.operations!='[]'
        AND w.created_at+60*w.minutes<=$1 THEN 'GRANT_EXPIRED'
    WHEN w.status='BUDGET_EXHAUSTED' OR (w.status='LEASED' AND w.expires_at<=$1) THEN 'OPEN'
    ELSE w.status END)='LEASED' AND w.version=n.version
        AND n.status NOT IN ('PRUNED','VERIFIED') AND (t.status='ACTIVE' OR
    (t.status='GOLDBACH_STANDBY' AND NOT (EXISTS (SELECT 1 FROM exploration_events origin WHERE origin.work_id=w.work_id
    AND origin.kind='goldbach_issued') OR
    (w.planner_agent='goldbach-gateway:auto' AND w.delegated_by!='goldbach-gateway')))) AND w.operator IS NOT NULL AND EXISTS (SELECT 1 FROM exploration_settings s WHERE s.task_id=w.task_id AND s.enabled=1) ORDER BY w.operator";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compact_live_capabilities_preserves_small_and_invalid_payloads() {
        assert_eq!(compact_live_capabilities("{}".into()), "{}");
        assert_eq!(compact_live_capabilities("{bad".into()), "{bad");
    }

    #[test]
    fn compact_live_capabilities_strips_inventory_and_spoofed_counts() {
        let raw = json!({
            "toolchain": "v4",
            "modules": ["Mathlib.A", "Mathlib.B"],
            "l2_modules": ["Goldbach.C"],
            "module_builds": ["Mathlib.A@1"],
            "l2_module_builds": ["Goldbach.C@1"],
            "__pm_module_count": 999,
            "__pm_l2_module_count": 888,
            "cached_overlays": ["ov1"]
        })
        .to_string();
        let out: Value = serde_json::from_str(&compact_live_capabilities(raw)).unwrap();
        assert_eq!(out["toolchain"], "v4");
        assert_eq!(out[LIVE_MODULE_COUNT_KEY], 2);
        assert_eq!(out[LIVE_L2_MODULE_COUNT_KEY], 1);
        assert_eq!(out["cached_overlays"], json!(["ov1"]));
        assert!(out.get("modules").is_none());
        assert!(out.get("l2_modules").is_none());
        assert!(out.get("module_builds").is_none());
        assert!(out.get("l2_module_builds").is_none());
    }
}
