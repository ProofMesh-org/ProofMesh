use super::{conflict, missing, DbResult};
use pm_domain::{projects::DispatchGuard, CheckpointEvent, CheckpointOutcome, CHECKPOINT_TARGET};
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};
use std::time::Duration;

pub(super) async fn acquire(
    db: &mut PgConnection,
    project: &str,
    work_id: &str,
    guard: &DispatchGuard,
    default_guard_ttl: Option<Duration>,
) -> DbResult<Value> {
    // Lock the bench first so a concurrent bind cannot take bench then wait
    // on a work row while this transaction takes work then waits on bench.
    sqlx::query("SELECT 1 FROM pm_project_benches WHERE project_id=$1 AND bench_id=(SELECT bench_id FROM pm_work_items WHERE project_id=$1 AND work_id=$2) FOR SHARE")
        .bind(project).bind(work_id).fetch_optional(&mut *db).await?;
    // External verifier updates take this row and then serialize through the
    // work row in the database trigger, so use the same lock order here.
    let verification: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT dispatch_state, verification_status, outcome
         FROM pm_delivery_verifications
         WHERE project_id=$1 AND delivery_id=$2 FOR UPDATE",
    )
    .bind(project)
    .bind(&guard.delivery_id)
    .fetch_optional(&mut *db)
    .await?;
    // The work row serializes submit, review, claims, and other guards.
    let work = sqlx::query(
        "SELECT w.version,w.lease_epoch,w.status,w.bench_id,w.manifest_version,
                b.enabled,b.manifest_version AS bench_manifest_version,
                w.kind AS work_kind,m.manifest->'delivery_kinds' AS delivery_kinds,
                w.spec->>'task_id' AS spec_task_id
         FROM pm_work_items w
         JOIN pm_project_benches b ON (b.project_id,b.bench_id)=(w.project_id,w.bench_id)
         JOIN pm_bench_manifests m ON (m.project_id,m.bench_id,m.version)=(w.project_id,w.bench_id,w.manifest_version)
         WHERE w.project_id=$1 AND w.work_id=$2 FOR UPDATE OF w",
    )
    .bind(project)
    .bind(work_id)
    .fetch_optional(&mut *db)
    .await?;
    let work_row = work.ok_or_else(missing)?;
    // Expire any stale active guards on this work row under the work lock so
    // the unique partial index (WHERE active) clears before inserting a new guard.
    sqlx::query(
        "UPDATE pm_project_dispatch_guards
         SET active=FALSE,
             released_at=COALESCE(released_at,clock_timestamp()),
             release_reason=COALESCE(release_reason,'expired')
         WHERE project_id=$1 AND work_id=$2
           AND active AND expires_at IS NOT NULL AND expires_at<=clock_timestamp()",
    )
    .bind(project)
    .bind(work_id)
    .execute(&mut *db)
    .await?;
    let work_version: i64 = work_row.try_get("version")?;
    let delivery = sqlx::query(
        "SELECT delivery_id,version AS delivery_version,lease_epoch AS delivery_epoch,
                kind AS delivery_kind,content_sha256,review_status,evidence_level
         FROM pm_deliveries
         WHERE project_id=$1 AND work_id=$2 AND version=$3 FOR UPDATE",
    )
    .bind(project)
    .bind(work_id)
    .bind(work_version)
    .fetch_optional(&mut *db)
    .await?;
    let Some(delivery_row) = delivery else {
        return Err(conflict("dispatch_target_not_current"));
    };
    let delivery_kind: String = delivery_row.try_get("delivery_kind")?;
    let delivery_kinds: Option<Value> = work_row.try_get("delivery_kinds")?;
    let Some(policy) = delivery_kinds
        .as_ref()
        .and_then(|kinds| kinds.get(&delivery_kind))
        .and_then(Value::as_object)
    else {
        return Err(conflict("dispatch_target_not_current"));
    };
    let auto_verify_cap = policy
        .get("auto_verify_capability")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let has_auto_verify = policy.contains_key("auto_verify_capability");
    let evidence_level: String = delivery_row.try_get("evidence_level")?;
    let manifest_evidence_ok = match policy
        .get("dispatch_evidence_levels")
        .and_then(Value::as_array)
    {
        Some(levels) => levels
            .iter()
            .filter_map(Value::as_str)
            .any(|level| level == evidence_level),
        None if has_auto_verify => !evidence_level.is_empty(),
        None => evidence_level == "l2_merged",
    };
    let caller_evidence_ok = guard
        .evidence_level
        .as_deref()
        .is_none_or(|expected| expected == evidence_level);
    let require_spec_task_id = policy
        .get("require_spec_task_id_match")
        .and_then(Value::as_bool)
        .unwrap_or(!has_auto_verify);
    let spec_task_id_ok = !require_spec_task_id
        || work_row
            .try_get::<Option<String>, _>("spec_task_id")?
            .as_deref()
            == Some(work_id);
    let matches = work_version == guard.work_version
        && work_row.try_get::<i64, _>("lease_epoch")? == guard.lease_epoch
        && work_row.try_get::<String, _>("status")? == "ACCEPTED"
        && work_row.try_get::<bool, _>("enabled")?
        && work_row.try_get::<String, _>("bench_id")? == guard.bench_id
        && work_row.try_get::<String, _>("manifest_version")? == guard.manifest_version
        && work_row.try_get::<String, _>("bench_manifest_version")? == guard.manifest_version
        && delivery_row.try_get::<String, _>("delivery_id")? == guard.delivery_id
        && delivery_row.try_get::<i64, _>("delivery_version")? == guard.work_version
        && delivery_row.try_get::<i64, _>("delivery_epoch")? == guard.lease_epoch
        && work_row.try_get::<String, _>("work_kind")? == guard.kind
        && spec_task_id_ok
        && delivery_row.try_get::<String, _>("content_sha256")? == guard.content_sha256
        && delivery_row.try_get::<String, _>("review_status")? == "accepted"
        && manifest_evidence_ok
        && caller_evidence_ok;
    if !matches {
        return Err(conflict("dispatch_target_not_current"));
    }
    // X02 SEAM-05: `lean4:l1` requires `verification_status == "verified"`,
    // while non-`lean4:l1` auto-verified capabilities (`lab725:holdout-check`,
    // `lean4:l1-glue`) accept signed completed passing receipts (`dispatch_state ==
    // "completed" && outcome == "passed"`) without falsely claiming Lean L1 proof verification.
    if has_auto_verify {
        let verified_ok = match (auto_verify_cap, verification.as_ref()) {
            (Some("lean4:l1"), Some((_, status, _))) => status == "verified",
            (Some(_), Some((dispatch_state, status, outcome))) => {
                status == "verified"
                    || (dispatch_state == "completed" && outcome.as_deref() == Some("passed"))
            }
            _ => false,
        };
        if !verified_ok {
            return Err(conflict("dispatch_target_not_current"));
        }
    }
    let tombstoned: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pm_project_dispatch_guard_tombstones WHERE guard_id=$1::uuid)",
    )
    .bind(&guard.guard_id)
    .fetch_one(&mut *db)
    .await?;
    if tombstoned {
        return Err(conflict("dispatch_guard_id_released"));
    }
    let ttl_secs: Option<f64> = guard
        .ttl_secs
        .map(|secs| Duration::from_secs(secs as u64))
        .or(default_guard_ttl)
        .map(|d| d.as_secs_f64());
    let inserted: Option<Value> = sqlx::query_scalar(
        "WITH now_ts AS (SELECT clock_timestamp() AS ts)
         INSERT INTO pm_project_dispatch_guards
         (guard_id,project_id,work_id,delivery_id,work_version,lease_epoch,
          manifest_version,bench_id,kind,content_sha256,active,acquired_at,expires_at)
         SELECT $1::uuid,$2,$3,$4,$5,$6,$7,$8,$9,$10,TRUE,ts,
                CASE WHEN $11::double precision IS NULL THEN NULL
                     ELSE ts + make_interval(secs => $11::double precision)
                END
         FROM now_ts
         ON CONFLICT (guard_id) DO NOTHING
         RETURNING jsonb_build_object('guard_id',guard_id::text,'active',active,'expires_at',expires_at)",
    )
    .bind(&guard.guard_id)
    .bind(project)
    .bind(work_id)
    .bind(&guard.delivery_id)
    .bind(guard.work_version)
    .bind(guard.lease_epoch)
    .bind(&guard.manifest_version)
    .bind(&guard.bench_id)
    .bind(&guard.kind)
    .bind(&guard.content_sha256)
    .bind(ttl_secs)
    .fetch_optional(&mut *db)
    .await?;
    if let Some(reply) = inserted {
        return Ok(reply);
    }
    let existing: Option<(bool, Value)> = sqlx::query_as(
        "SELECT project_id=$2 AND work_id=$3 AND delivery_id=$4 AND work_version=$5
             AND lease_epoch=$6 AND manifest_version=$7 AND bench_id=$8 AND kind=$9
             AND content_sha256=$10 AND active
             AND (expires_at IS NULL OR expires_at > clock_timestamp()),
             jsonb_build_object('guard_id',guard_id::text,'active',active,'expires_at',expires_at)
         FROM pm_project_dispatch_guards WHERE guard_id=$1::uuid FOR UPDATE",
    )
    .bind(&guard.guard_id)
    .bind(project)
    .bind(work_id)
    .bind(&guard.delivery_id)
    .bind(guard.work_version)
    .bind(guard.lease_epoch)
    .bind(&guard.manifest_version)
    .bind(&guard.bench_id)
    .bind(&guard.kind)
    .bind(&guard.content_sha256)
    .fetch_optional(&mut *db)
    .await?;
    match existing {
        Some((true, reply)) => Ok(reply),
        _ => Err(conflict("dispatch_guard_id_reused")),
    }
}

pub(super) async fn release(
    db: &mut PgConnection,
    project: &str,
    work_id: &str,
    guard_id: &str,
) -> DbResult<Value> {
    // Work lock makes release and acquire linearizable even when release
    // arrives before a delayed acquire request.
    sqlx::query("SELECT 1 FROM pm_work_items WHERE project_id=$1 AND work_id=$2 FOR UPDATE")
        .bind(project)
        .bind(work_id)
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(missing)?;
    let existing: Option<(String, String)> = sqlx::query_as(
        "SELECT project_id,work_id FROM pm_project_dispatch_guards WHERE guard_id=$1::uuid FOR UPDATE"
    ).bind(guard_id).fetch_optional(&mut *db).await?;
    if existing
        .as_ref()
        .is_some_and(|(p, w)| p != project || w != work_id)
    {
        return Err(conflict("dispatch_guard_scope_mismatch"));
    }
    let prior_tombstone: Option<(String, String)> = sqlx::query_as(
        "SELECT project_id,work_id FROM pm_project_dispatch_guard_tombstones WHERE guard_id=$1::uuid"
    ).bind(guard_id).fetch_optional(&mut *db).await?;
    if prior_tombstone
        .as_ref()
        .is_some_and(|(p, w)| p != project || w != work_id)
    {
        return Err(conflict("dispatch_guard_scope_mismatch"));
    }
    let row = sqlx::query(
        "UPDATE pm_project_dispatch_guards
         SET active=FALSE,
             released_at=COALESCE(released_at,clock_timestamp()),
             release_reason=COALESCE(release_reason,'released')
         WHERE guard_id=$1::uuid AND project_id=$2 AND work_id=$3
         RETURNING active",
    )
    .bind(guard_id)
    .bind(project)
    .bind(work_id)
    .fetch_optional(&mut *db)
    .await?;
    if row.is_none() && prior_tombstone.is_none() {
        // Release-before-acquire installs a permanent tombstone. The FK
        // identity is attached when the subsequent acquire is rejected.
        let inserted = sqlx::query(
            "INSERT INTO pm_project_dispatch_guard_tombstones(guard_id,project_id,work_id)
             VALUES($1::uuid,$2,$3) ON CONFLICT (guard_id) DO NOTHING",
        )
        .bind(guard_id)
        .bind(project)
        .bind(work_id)
        .execute(&mut *db)
        .await?;
        if inserted.rows_affected() == 0 {
            let raced: Option<(String, String)> = sqlx::query_as(
                "SELECT project_id,work_id FROM pm_project_dispatch_guard_tombstones WHERE guard_id=$1::uuid",
            )
            .bind(guard_id)
            .fetch_optional(&mut *db)
            .await?;
            if raced
                .as_ref()
                .is_some_and(|(p, w)| p != project || w != work_id)
            {
                return Err(conflict("dispatch_guard_scope_mismatch"));
            }
        }
    }
    Ok(json!({"guard_id":guard_id,"active":false}))
}

pub(super) async fn force_release(
    db: &mut PgConnection,
    project: &str,
    work_id: &str,
    guard_id: Option<&str>,
    actor: &str,
    reason: &str,
) -> DbResult<Value> {
    sqlx::query("SELECT 1 FROM pm_work_items WHERE project_id=$1 AND work_id=$2 FOR UPDATE")
        .bind(project)
        .bind(work_id)
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(missing)?;
    let resolved_guard_id = match guard_id {
        Some(id) => id.to_owned(),
        None => sqlx::query_scalar::<_, String>(
            "SELECT guard_id::text FROM pm_project_dispatch_guards
             WHERE project_id=$1 AND work_id=$2 AND active FOR UPDATE",
        )
        .bind(project)
        .bind(work_id)
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(missing)?,
    };
    let existing: Option<(String, String)> = sqlx::query_as(
        "SELECT project_id,work_id FROM pm_project_dispatch_guards WHERE guard_id=$1::uuid FOR UPDATE",
    )
    .bind(&resolved_guard_id)
    .fetch_optional(&mut *db)
    .await?;
    if existing
        .as_ref()
        .is_some_and(|(p, w)| p != project || w != work_id)
    {
        return Err(conflict("dispatch_guard_scope_mismatch"));
    }
    let prior_tombstone: Option<(String, String)> = sqlx::query_as(
        "SELECT project_id,work_id FROM pm_project_dispatch_guard_tombstones WHERE guard_id=$1::uuid",
    )
    .bind(&resolved_guard_id)
    .fetch_optional(&mut *db)
    .await?;
    if prior_tombstone
        .as_ref()
        .is_some_and(|(p, w)| p != project || w != work_id)
    {
        return Err(conflict("dispatch_guard_scope_mismatch"));
    }
    let updated: Option<(String, Option<String>)> = sqlx::query_as(
        "UPDATE pm_project_dispatch_guards
         SET active=FALSE,
             released_at=COALESCE(released_at,clock_timestamp()),
             release_reason=COALESCE(release_reason,'admin_force_released'),
             release_note=CASE WHEN active THEN $4 ELSE release_note END
         WHERE guard_id=$1::uuid AND project_id=$2 AND work_id=$3
         RETURNING release_reason, release_note",
    )
    .bind(&resolved_guard_id)
    .bind(project)
    .bind(work_id)
    .bind(reason)
    .fetch_optional(&mut *db)
    .await?;
    let (release_reason, release_note) = match updated {
        Some((r, note)) => (r, note),
        None => {
            if prior_tombstone.is_none() {
                let inserted = sqlx::query(
                    "INSERT INTO pm_project_dispatch_guard_tombstones
                     (guard_id,project_id,work_id,release_note)
                     VALUES($1::uuid,$2,$3,$4) ON CONFLICT (guard_id) DO NOTHING",
                )
                .bind(&resolved_guard_id)
                .bind(project)
                .bind(work_id)
                .bind(reason)
                .execute(&mut *db)
                .await?;
                if inserted.rows_affected() == 0 {
                    let raced: Option<(String, String)> = sqlx::query_as(
                        "SELECT project_id,work_id FROM pm_project_dispatch_guard_tombstones WHERE guard_id=$1::uuid",
                    )
                    .bind(&resolved_guard_id)
                    .fetch_optional(&mut *db)
                    .await?;
                    if raced
                        .as_ref()
                        .is_some_and(|(p, w)| p != project || w != work_id)
                    {
                        return Err(conflict("dispatch_guard_scope_mismatch"));
                    }
                }
            }
            ("admin_force_released".to_owned(), Some(reason.to_owned()))
        }
    };
    super::event(
        db,
        project,
        work_id,
        actor,
        "dispatch_guard.force_released",
        None,
    )
    .await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "projects", "dispatch_guard.force_released")
            .outcome(CheckpointOutcome::Ok)
            .detail_kv("actor", json!(actor))
            .detail_kv("project", json!(project))
            .detail_kv("work_id", json!(work_id))
            .detail_kv("guard_id", json!(resolved_guard_id))
            .detail_kv("reason", json!(reason));
        tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %ev.to_json_line());
    }
    Ok(json!({
        "guard_id": resolved_guard_id,
        "active": false,
        "release_reason": release_reason,
        "release_note": release_note,
    }))
}
