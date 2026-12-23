use super::{conflict, missing, DbResult};
use pm_domain::projects::DispatchGuard;
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};

pub(super) async fn acquire(
    db: &mut PgConnection,
    project: &str,
    work_id: &str,
    guard: &DispatchGuard,
) -> DbResult<Value> {
    // Lock the bench first so a concurrent bind cannot take bench then wait
    // on a work row while this transaction takes work then waits on bench.
    sqlx::query("SELECT 1 FROM pm_project_benches WHERE project_id=$1 AND bench_id=(SELECT bench_id FROM pm_work_items WHERE project_id=$1 AND work_id=$2) FOR SHARE")
        .bind(project).bind(work_id).fetch_optional(&mut *db).await?;
    // External verifier updates take this row and then serialize through the
    // work row in the database trigger, so use the same lock order here.
    let verification: Option<String> = sqlx::query_scalar(
        "SELECT verification_status FROM pm_delivery_verifications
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
                d.delivery_id,d.version AS delivery_version,d.lease_epoch AS delivery_epoch,
                w.kind AS work_kind,d.kind AS delivery_kind,d.content_sha256,d.review_status,d.evidence_level,
                (m.manifest->'delivery_kinds'->d.kind) ? 'auto_verify_capability' AS auto_verify,
                w.spec->>'task_id' AS spec_task_id
         FROM pm_work_items w
         JOIN pm_project_benches b ON (b.project_id,b.bench_id)=(w.project_id,w.bench_id)
         JOIN pm_bench_manifests m ON (m.project_id,m.bench_id,m.version)=(w.project_id,w.bench_id,w.manifest_version)
         JOIN pm_deliveries d ON (d.project_id,d.work_id,d.version)=(w.project_id,w.work_id,w.version)
         WHERE w.project_id=$1 AND w.work_id=$2 FOR UPDATE OF w,d"
    ).bind(project).bind(work_id).fetch_optional(&mut *db).await?;
    let row = work.ok_or_else(missing)?;
    let matches = row.try_get::<i64, _>("version")? == guard.work_version
        && row.try_get::<i64, _>("lease_epoch")? == guard.lease_epoch
        && row.try_get::<String, _>("status")? == "ACCEPTED"
        && row.try_get::<bool, _>("enabled")?
        && row.try_get::<String, _>("bench_id")? == guard.bench_id
        && row.try_get::<String, _>("manifest_version")? == guard.manifest_version
        && row.try_get::<String, _>("bench_manifest_version")? == guard.manifest_version
        && row.try_get::<String, _>("delivery_id")? == guard.delivery_id
        && row.try_get::<i64, _>("delivery_version")? == guard.work_version
        && row.try_get::<i64, _>("delivery_epoch")? == guard.lease_epoch
        && row.try_get::<String, _>("work_kind")? == guard.kind
        && row.try_get::<Option<String>, _>("spec_task_id")?.as_deref() == Some(work_id)
        && row.try_get::<String, _>("content_sha256")? == guard.content_sha256
        && row.try_get::<String, _>("review_status")? == "accepted"
        && row.try_get::<String, _>("evidence_level")? == "l2_merged";
    if !matches {
        return Err(conflict("dispatch_target_not_current"));
    }
    if row.try_get::<bool, _>("auto_verify")? && verification.as_deref() != Some("verified") {
        return Err(conflict("dispatch_target_not_current"));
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
    let inserted = sqlx::query(
        "INSERT INTO pm_project_dispatch_guards
         (guard_id,project_id,work_id,delivery_id,work_version,lease_epoch,manifest_version,bench_id,kind,content_sha256,active)
         VALUES ($1::uuid,$2,$3,$4,$5,$6,$7,$8,$9,$10,TRUE)
         ON CONFLICT (guard_id) DO NOTHING"
    ).bind(&guard.guard_id).bind(project).bind(work_id).bind(&guard.delivery_id)
     .bind(guard.work_version).bind(guard.lease_epoch).bind(&guard.manifest_version)
     .bind(&guard.bench_id).bind(&guard.kind).bind(&guard.content_sha256)
     .execute(&mut *db).await?;
    if inserted.rows_affected() == 0 {
        let same: Option<bool> = sqlx::query_scalar(
            "SELECT project_id=$2 AND work_id=$3 AND delivery_id=$4 AND work_version=$5
                 AND lease_epoch=$6 AND manifest_version=$7 AND bench_id=$8 AND kind=$9
                 AND content_sha256=$10 AND active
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
        .await?
        .flatten();
        if same != Some(true) {
            return Err(conflict("dispatch_guard_id_reused"));
        }
    }
    Ok(json!({"guard_id":guard.guard_id,"active":true}))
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
        "UPDATE pm_project_dispatch_guards SET active=FALSE,released_at=COALESCE(released_at,clock_timestamp())
         WHERE guard_id=$1::uuid AND project_id=$2 AND work_id=$3
         RETURNING active"
    ).bind(guard_id).bind(project).bind(work_id).fetch_optional(&mut *db).await?;
    if row.is_none() && prior_tombstone.is_none() {
        // Release-before-acquire installs a permanent tombstone. The FK
        // identity is attached when the subsequent acquire is rejected.
        sqlx::query("INSERT INTO pm_project_dispatch_guard_tombstones(guard_id,project_id,work_id) VALUES($1::uuid,$2,$3) ON CONFLICT DO NOTHING")
            .bind(guard_id).bind(project).bind(work_id).execute(&mut *db).await?;
    }
    Ok(json!({"guard_id":guard_id,"active":false}))
}
