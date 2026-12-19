use crate::DataError;
use pm_domain::{BuildDetailRecord, LiveCapacityRaw, PoolHostRecord, WorkerDispatchRecord};
use sqlx::{PgConnection, Row};

// Both dispatch and the live capacity view use worker alias w and $1 = now.
macro_rules! live_leases {
    () => {
        "(SELECT count(*) FROM verification_jobs j WHERE j.worker_id=w.worker_id AND j.status='CLAIMED' AND j.lease_expires_at>$1)
    + (SELECT count(*) FROM module_build_jobs b WHERE b.worker_id=w.worker_id AND b.status='CLAIMED' AND b.lease_expires_at>$1)
    + (SELECT count(*) FROM certificate_jobs j JOIN verifier_admissions a ON a.token_hash=j.worker_admission
       WHERE j.worker_id=w.worker_id AND j.status='CLAIMED' AND j.lease_expires_at>$1 AND a.expires_at>$1)"
    };
}

const WORKERS: &str = concat!("SELECT w.worker_id, w.selfcheck_interval, w.selfcheck_state,
    CASE WHEN $2 THEN w.cooldown_note END AS cooldown_note,
    CASE WHEN $2 THEN w.cooldown_reason END AS cooldown_reason,
    CASE WHEN $2 THEN w.selfcheck_due_at END AS selfcheck_due_at,
    CASE WHEN $2 THEN w.selfcheck_at END AS selfcheck_at,
    CASE WHEN $2 THEN w.selfcheck_result END AS selfcheck_result,
    CASE WHEN $2 THEN w.selfcheck_challenge END AS selfcheck_challenge,
    EXISTS(SELECT 1 FROM verifier_admissions a WHERE a.worker_id=w.worker_id
           AND a.tier='heavy' AND a.expires_at>$1) AS advanced,
    (SELECT c.until FROM verifier_member_cooldowns c WHERE c.member_id=w.member_id
     AND (c.reason IS DISTINCT FROM 'WORKER_ID_CHURN' OR NOT EXISTS (
       SELECT 1 FROM verifier_worker_owners o WHERE o.worker_id=w.worker_id
       AND (o.first_seen_at<c.churn_since OR (w.jobs_completed>0 AND w.jobs_failed_env=0))))) AS principal_until,
", live_leases!(), " AS leased
    FROM verifier_workers w");

/// A report may arrive before a claim reply or after a completion. It can
/// trigger repair of drift left by older Hosts, but never sets the count.
/// Run after the heartbeat UPSERT locks the worker, with a fresh statement
/// snapshot. Include expired claims pending the release trigger, which still
/// owns their decrement. Do not lock job rows in worker -> job order.
pub(super) async fn reconcile_slots(
    db: &mut PgConnection,
    worker_id: &str,
) -> Result<(), DataError> {
    sqlx::query(
        "WITH slots AS MATERIALIZED (
             SELECT ((SELECT count(*) FROM verification_jobs WHERE worker_id=$1 AND status='CLAIMED')
                   + (SELECT count(*) FROM module_build_jobs WHERE worker_id=$1 AND status='CLAIMED')
                   + (SELECT count(*) FROM certificate_jobs WHERE worker_id=$1 AND status='CLAIMED'))::integer AS n
         )
         UPDATE verifier_workers w SET active_jobs=slots.n FROM slots
         WHERE w.worker_id=$1 AND w.active_jobs <> slots.n",
    ).bind(worker_id).execute(db).await?;
    Ok(())
}

/// Call under the worker lock. Count live leases as a second fence, including
/// during upgrades when earlier Hosts could overwrite the counter.
pub(super) async fn has_slot(
    db: &mut PgConnection,
    worker_id: &str,
    now: f64,
) -> Result<bool, DataError> {
    const AVAILABLE: &str = concat!(
        "SELECT w.active_jobs < LEAST(w.max_concurrency, 1024) AND (",
        live_leases!(),
        ") < LEAST(w.max_concurrency, 1024) FROM verifier_workers w WHERE w.worker_id = $2"
    );
    Ok(sqlx::query_scalar(AVAILABLE)
        .bind(now)
        .bind(worker_id)
        .fetch_one(db)
        .await?)
}

const QUEUED: &str = "SELECT CASE WHEN requires_mathlib=1 AND kind IN ('L1','AXIOMS')
        THEN 'L1_MATHLIB' ELSE kind END AS lane, count(*),
        count(*) FILTER (WHERE expires_at IS NULL AND result_json IS NOT NULL)
    FROM verification_jobs WHERE status='QUEUED' GROUP BY lane";

const BUILDS: &str = "SELECT status, CASE WHEN inventory_field='l2_modules'
        THEN 'BUILD_L2' ELSE 'BUILD_L1' END AS lane, count(*)
    FROM module_build_jobs GROUP BY status,lane";

const BUILD_DETAILS: &str = "WITH latest AS (
        SELECT build_key,module,status,attempts,diagnostic,assigned_worker,updated_at
        FROM module_build_jobs ORDER BY updated_at DESC,build_key LIMIT 50
    ), waiting AS (
        SELECT d.value AS build_key,count(*) AS n FROM verification_jobs j
        CROSS JOIN LATERAL pm_json_each(j.blocked_on) AS d
        JOIN latest ON latest.build_key=d.value WHERE j.status='QUEUED' GROUP BY d.value
    ) SELECT b.module,b.status,b.attempts,b.diagnostic,b.assigned_worker,coalesce(w.n,0) AS waiting_jobs
    FROM latest b LEFT JOIN waiting w USING(build_key) ORDER BY b.updated_at DESC,b.build_key";

pub(super) async fn host(db: &mut PgConnection) -> Result<Option<PoolHostRecord>, DataError> {
    let row = sqlx::query_as(
        "SELECT mode,backend,worker_stale_seconds FROM verifier_host WHERE singleton=1",
    )
    .fetch_optional(db)
    .await?;
    Ok(
        row.map(|(mode, backend, worker_stale_seconds)| PoolHostRecord {
            mode,
            backend,
            worker_stale_seconds,
        }),
    )
}

pub(super) async fn fetch(
    db: &mut PgConnection,
    now: f64,
    private: bool,
) -> Result<LiveCapacityRaw, DataError> {
    let mut raw = LiveCapacityRaw {
        host: host(db).await?,
        ..Default::default()
    };
    for row in sqlx::query(WORKERS)
        .bind(now)
        .bind(private)
        .fetch_all(&mut *db)
        .await?
    {
        raw.workers.insert(
            row.try_get("worker_id")?,
            WorkerDispatchRecord {
                leased: row.try_get("leased")?,
                advanced: row.try_get("advanced")?,
                principal_until: row.try_get("principal_until")?,
                cooldown_reason: row.try_get("cooldown_reason")?,
                cooldown_note: row.try_get("cooldown_note")?,
                selfcheck_interval: row.try_get("selfcheck_interval")?,
                selfcheck_due_at: row.try_get("selfcheck_due_at")?,
                selfcheck_at: row.try_get("selfcheck_at")?,
                selfcheck_state: row.try_get("selfcheck_state")?,
                selfcheck_result: row.try_get("selfcheck_result")?,
                selfcheck_challenge: row.try_get("selfcheck_challenge")?,
            },
        );
    }
    let queued = sqlx::query_as::<_, (String, i64, i64)>(QUEUED)
        .fetch_all(&mut *db)
        .await?;
    for (lane, count, deferred) in queued {
        if deferred > 0 {
            raw.deferred.insert(lane.clone(), deferred);
        }
        raw.queued.insert(lane, count);
    }
    let builds = sqlx::query_as::<_, (String, String, i64)>(BUILDS)
        .fetch_all(&mut *db)
        .await?;
    for (status, lane, count) in builds {
        if status == "QUEUED" {
            raw.queued.insert(lane, count);
        }
        *raw.module_builds.entry(status).or_default() += count;
    }
    let certificates =
        sqlx::query_scalar("SELECT count(*) FROM certificate_jobs WHERE status='QUEUED'")
            .fetch_one(&mut *db)
            .await?;
    raw.queued.insert("CERTIFICATE".into(), certificates);
    raw.quorum_conflicts =
        sqlx::query_scalar("SELECT count(*) FROM verification_jobs WHERE quorum_conflict=1")
            .fetch_one(&mut *db)
            .await?;
    if private {
        for row in sqlx::query(BUILD_DETAILS).fetch_all(db).await? {
            raw.build_details.push(BuildDetailRecord {
                module: row.try_get("module")?,
                status: row.try_get("status")?,
                attempts: row.try_get("attempts")?,
                diagnostic: row.try_get("diagnostic")?,
                assigned_worker: row.try_get("assigned_worker")?,
                waiting_jobs: row.try_get("waiting_jobs")?,
            });
        }
    }
    Ok(raw)
}
