use super::{
    cluster, conflict, event,
    runner::{verification, RunnerVerification},
    DbResult, Failure, PgRepositories, ProjectRunnerPreflight,
};
use pm_domain::projects::{Claim, NewWork, Source};
use serde_json::{json, Value};
use sqlx::PgConnection;
use std::time::Duration;

pub(super) async fn create(
    db: &mut PgConnection,
    p: &str,
    actor: &str,
    w: &NewWork,
    policy: Option<&dyn ProjectRunnerPreflight>,
) -> DbResult<Value> {
    // Pause/rebind and admission have a single ordering. Readers of the same
    // binding share this lock; there is no project-wide work queue mutex.
    // Read the immutable manifest in a separate statement. A lock wait can
    // expose a new binding whose manifest isn't in this statement's snapshot.
    let (enabled, version): (bool, String) = sqlx::query_as(
        "SELECT enabled, manifest_version FROM pm_project_benches
         WHERE project_id=$1 AND bench_id=$2 FOR SHARE",
    )
    .bind(p)
    .bind(&w.bench_id)
    .fetch_one(&mut *db)
    .await?;
    let mut sources = w.effective_sources();
    sources.sort_by(|a, b| {
        a.delivery_id
            .cmp(&b.delivery_id)
            .then(a.version.cmp(&b.version))
    });
    let src = sources.first().map(|s| s.delivery_id.as_str());
    let source_version = sources.first().map(|s| s.version);
    let receipt = json!({"project_id":p,"bench_id":w.bench_id,"work_id":w.work_id,
        "manifest_version":w.manifest_version,"source":sources.first(),"sources":sources});
    // Replay a committed create after the binding has changed or paused.
    if existing(db, p, actor, w, &sources).await? {
        return Ok(receipt);
    }
    if !enabled {
        return Err(conflict("bench_paused"));
    }
    if version != w.manifest_version {
        return Err(conflict("manifest_changed"));
    }
    let (supported, delivery_kinds): (bool, Value) = sqlx::query_as(
        "SELECT (manifest->'work_kinds') ? $4, manifest->'delivery_kinds' FROM pm_bench_manifests
         WHERE project_id=$1 AND bench_id=$2 AND version=$3",
    )
    .bind(p)
    .bind(&w.bench_id)
    .bind(&version)
    .bind(&w.kind)
    .fetch_one(&mut *db)
    .await?;
    if !supported {
        return Err(conflict("unsupported_work_kind"));
    }
    if let RunnerVerification::Automatic(check) = verification(&w.spec, policy)? {
        check
            .check_work(p, &w.spec, &delivery_kinds)
            .map_err(Failure)?;
    }
    for source in &sources {
        // A reviewed version is terminal. Never trust a source status or
        // evidence supplied by the caller, even for cross-bench references.
        let accepted: bool = sqlx::query_scalar(
            "SELECT review_status='accepted' AND version=$3
            FROM pm_deliveries WHERE project_id=$1 AND delivery_id=$2",
        )
        .bind(p)
        .bind(&source.delivery_id)
        .bind(source.version)
        .fetch_one(&mut *db)
        .await?;
        if !accepted {
            return Err(conflict("accepted_source_version_required"));
        }
    }
    let inserted = sqlx::query(
        "INSERT INTO pm_work_items
        (project_id,work_id,bench_id,manifest_version,kind,title,spec,created_by,
         source_delivery_id,source_version)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT DO NOTHING",
    )
    .bind(p)
    .bind(&w.work_id)
    .bind(&w.bench_id)
    .bind(&w.manifest_version)
    .bind(&w.kind)
    .bind(&w.title)
    .bind(&w.spec)
    .bind(actor)
    .bind(src)
    .bind(source_version)
    .execute(&mut *db)
    .await?;
    if inserted.rows_affected() == 1 {
        for source in &sources {
            sqlx::query(
                "INSERT INTO pm_work_sources
                    (project_id,work_id,source_delivery_id,source_version)
                 VALUES ($1,$2,$3,$4)",
            )
            .bind(p)
            .bind(&w.work_id)
            .bind(&source.delivery_id)
            .bind(source.version)
            .execute(&mut *db)
            .await?;
        }
        event(db, p, &w.work_id, actor, "work.created", src).await?;
    } else if !existing(db, p, actor, w, &sources).await? {
        return Err(conflict("work_id_conflict"));
    }
    Ok(receipt)
}

async fn existing(
    db: &mut PgConnection,
    p: &str,
    actor: &str,
    w: &NewWork,
    sources: &[Source],
) -> DbResult<bool> {
    let sources_json = Value::Array(
        sources
            .iter()
            .map(|source| json!([source.delivery_id, source.version]))
            .collect(),
    );
    let same: Option<bool> = sqlx::query_scalar(
        "SELECT created_by=$3 AND bench_id=$4 AND manifest_version=$5
        AND kind=$6 AND title=$7 AND spec=$8 AND source_delivery_id IS NOT DISTINCT FROM $9
        AND source_version IS NOT DISTINCT FROM $10
        AND (SELECT coalesce(jsonb_agg(jsonb_build_array(source_delivery_id, source_version)
             ORDER BY source_delivery_id, source_version), '[]'::jsonb)
             FROM pm_work_sources WHERE project_id=$1 AND work_id=$2) = $11::jsonb
        FROM pm_work_items WHERE project_id=$1 AND work_id=$2",
    )
    .bind(p)
    .bind(&w.work_id)
    .bind(actor)
    .bind(&w.bench_id)
    .bind(&w.manifest_version)
    .bind(&w.kind)
    .bind(&w.title)
    .bind(&w.spec)
    .bind(sources.first().map(|s| s.delivery_id.as_str()))
    .bind(sources.first().map(|s| s.version))
    .bind(&sources_json)
    .fetch_optional(db)
    .await?;
    match same {
        Some(false) => Err(conflict("work_id_conflict")),
        other => Ok(other.is_some()),
    }
}

// Project work has no v3 task identity. A project or work with the same
// name as a focused v3 task must not become eligible by coincidence.
pub(super) async fn dispatch_allowed(db: &mut PgConnection) -> DbResult<bool> {
    let now: f64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::float8")
        .fetch_one(&mut *db)
        .await?;
    Ok(cluster::policy(db, now).await?.mode == "normal")
}

pub(super) async fn claim(
    repo: &PgRepositories,
    db: &mut PgConnection,
    p: &str,
    w: &str,
    actor: &str,
    c: &Claim,
    ttl: Duration,
) -> DbResult<Value> {
    let enabled: bool = sqlx::query_scalar(
        "SELECT b.enabled FROM pm_project_benches b
        JOIN pm_work_items w USING(project_id,bench_id)
        WHERE w.project_id=$1 AND w.work_id=$2 FOR SHARE OF b",
    )
    .bind(p)
    .bind(w)
    .fetch_one(&mut *db)
    .await?;
    if !enabled {
        return Err(conflict("bench_paused"));
    }
    // Check the wall clock after waiting for the previous writer. Reclaiming
    // an expired lease advances its epoch without mutating the pinned work.
    sqlx::query("SELECT FROM pm_work_items WHERE project_id=$1 AND work_id=$2 FOR UPDATE")
        .bind(p)
        .bind(w)
        .fetch_one(&mut *db)
        .await?;
    if !dispatch_allowed(db).await? {
        return Err(conflict("dispatch_restricted"));
    }
    if repo.draining() {
        return Err(conflict("host_draining"));
    }
    let result: Value = sqlx::query_scalar(
        "UPDATE pm_work_items SET status='LEASED', holder_id=$3,
        expires_at=clock_timestamp()+make_interval(secs=>$4), lease_epoch=lease_epoch+1
        WHERE project_id=$1 AND work_id=$2 AND version=$5 AND lease_epoch=$6
          AND (status='OPEN' OR (status='LEASED' AND expires_at<=clock_timestamp()))
        RETURNING jsonb_build_object('project_id',project_id,'work_id',work_id,'work_version',version,
            'manifest_version',manifest_version,'bench_id',bench_id,'holder_id',holder_id,
            'lease_epoch',lease_epoch,'expires_at',expires_at)",
    )
    .bind(p)
    .bind(w)
    .bind(actor)
    .bind(ttl.as_secs_f64())
    .bind(c.work_version)
    .bind(c.expected_epoch)
    .fetch_optional(&mut *db)
    .await?
    .ok_or_else(|| conflict("work_not_claimable"))?;
    event(db, p, w, actor, "work.claimed", None).await?;
    Ok(result)
}

pub(super) async fn get(db: &mut PgConnection, p: &str, w: &str) -> DbResult<Value> {
    let result: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('project_id',w.project_id,'work_id',w.work_id,
            'work_version',w.version,'bench_id',w.bench_id,'manifest_version',w.manifest_version,
            'manifest',m.manifest,'enabled',b.enabled,'kind',w.kind,'title',w.title,'spec',w.spec,
            'verification_status',COALESCE(own_v.verification_status,'unverified'),'lease_epoch',w.lease_epoch,
            'status',CASE WHEN w.expires_at<=statement_timestamp() THEN 'OPEN' ELSE w.status END,
            'holder_id',CASE WHEN w.expires_at>statement_timestamp() THEN w.holder_id END,
            'expires_at',CASE WHEN w.expires_at>statement_timestamp() THEN w.expires_at END,
            'delivery_id',own.delivery_id,
            'active_dispatch_guard',CASE WHEN g.guard_id IS NOT NULL THEN jsonb_build_object(
                'guard_id',g.guard_id::text,'delivery_id',g.delivery_id,
                'acquired_at',g.acquired_at,'expires_at',g.expires_at) END,
            'source',CASE WHEN d.delivery_id IS NOT NULL THEN jsonb_build_object(
                'project_id',d.project_id,'work_id',d.work_id,'delivery_id',d.delivery_id,
                'version',d.version,'evidence_level',d.evidence_level,'content_sha256',d.content_sha256,
                'verification_status',COALESCE(src_v.verification_status,'unverified'),'review_status',d.review_status,'reviewer_id',d.reviewer_id) END,
            'sources',(SELECT coalesce(jsonb_agg(jsonb_build_object(
                'project_id',sd.project_id,'work_id',sd.work_id,'delivery_id',sd.delivery_id,
                'version',sd.version,'evidence_level',sd.evidence_level,'content_sha256',sd.content_sha256,
                'verification_status',COALESCE(sv.verification_status,'unverified'),'review_status',sd.review_status,'reviewer_id',sd.reviewer_id
                ) ORDER BY sd.delivery_id,sd.version),'[]'::jsonb)
                FROM pm_work_sources s JOIN pm_deliveries sd
                  ON (sd.project_id,sd.delivery_id,sd.version)=(s.project_id,s.source_delivery_id,s.source_version)
                LEFT JOIN pm_delivery_verifications sv
                  ON (sv.project_id,sv.delivery_id)=(sd.project_id,sd.delivery_id)
                WHERE s.project_id=w.project_id AND s.work_id=w.work_id),
            'events',(SELECT coalesce(jsonb_agg(e ORDER BY e.event_id),'[]'::jsonb) FROM
                (SELECT event_id,event_kind,actor_id,work_version,lease_epoch,delivery_id,created_at
                 FROM pm_work_events WHERE project_id=$1 AND work_id=$2 ORDER BY event_id DESC LIMIT 64) e))
         FROM pm_work_items w
         JOIN pm_bench_manifests m ON (m.project_id,m.bench_id,m.version)=(w.project_id,w.bench_id,w.manifest_version)
         JOIN pm_project_benches b ON (b.project_id,b.bench_id)=(w.project_id,w.bench_id)
         LEFT JOIN pm_deliveries d ON (d.project_id,d.delivery_id,d.version)=(w.project_id,w.source_delivery_id,w.source_version)
         LEFT JOIN pm_delivery_verifications src_v ON (src_v.project_id,src_v.delivery_id)=(d.project_id,d.delivery_id)
         LEFT JOIN pm_deliveries own ON (own.project_id,own.work_id,own.version)=(w.project_id,w.work_id,w.version)
         LEFT JOIN pm_delivery_verifications own_v ON (own_v.project_id,own_v.delivery_id)=(own.project_id,own.delivery_id)
         LEFT JOIN pm_project_dispatch_guards g
           ON (g.project_id,g.work_id)=(w.project_id,w.work_id)
          AND g.active AND (g.expires_at IS NULL OR g.expires_at>statement_timestamp())
         WHERE w.project_id=$1 AND w.work_id=$2",
    )
    .bind(p)
    .bind(w)
    .fetch_one(db)
    .await?;
    Ok(result)
}
