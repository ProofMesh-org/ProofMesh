use super::{
    conflict, event, forbidden,
    runner::{verification, RunnerVerification},
    DbResult, Failure, ProjectRunnerPreflight,
};
use pm_domain::projects::{Decision, Review, Submission};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row};

pub(super) async fn submit(
    db: &mut PgConnection,
    p: &str,
    w: &str,
    actor: &str,
    s: &Submission,
    policy: Option<&dyn ProjectRunnerPreflight>,
) -> DbResult<Value> {
    // Serialize attempts on the work row, then read receipts in a new
    // READ COMMITTED statement. This also handles the loser of a network retry.
    let work = sqlx::query(
        "SELECT w.bench_id,w.manifest_version,b.enabled,
            CASE WHEN w.spec ? 'runner_verification' THEN w.spec END AS runner_spec,
            (m.manifest->'delivery_kinds') ? $3 AS supported,
            m.manifest->'delivery_kinds'->$3->>'auto_verify_capability' AS auto_verify_capability
        FROM pm_work_items w JOIN pm_bench_manifests m
          ON (m.project_id,m.bench_id,m.version)=(w.project_id,w.bench_id,w.manifest_version)
        JOIN pm_project_benches b ON (b.project_id,b.bench_id)=(w.project_id,w.bench_id)
        WHERE w.project_id=$1 AND w.work_id=$2 FOR UPDATE OF w",
    )
    .bind(p)
    .bind(w)
    .bind(&s.kind)
    .fetch_one(&mut *db)
    .await?;
    let previous: Option<(String, bool)> = sqlx::query_as(
        "SELECT delivery_id,version=$5 AND lease_epoch=$6 AND kind=$7 AND input_fingerprint=$8
            AND config_sha256=$9 AND evidence_level=$10 AND content=$11
         FROM pm_deliveries WHERE project_id=$1 AND work_id=$2 AND author_id=$3 AND request_id=$4",
    )
    .bind(p)
    .bind(w)
    .bind(actor)
    .bind(&s.request_id)
    .bind(s.work_version)
    .bind(s.lease_epoch)
    .bind(&s.kind)
    .bind(&s.input_fingerprint)
    .bind(&s.config_sha256)
    .bind(&s.evidence_level)
    .bind(&s.content)
    .fetch_optional(&mut *db)
    .await?;
    let digest = format!("{:x}", Sha256::digest(s.content.as_bytes()));
    let delivery_id = match previous {
        Some((_, false)) => return Err(conflict("request_id_conflict")),
        Some((id, true)) => id,
        None => {
            if !work.try_get::<bool, _>("supported")? {
                return Err(conflict("unsupported_delivery_kind"));
            }
            let changed = sqlx::query(
                "UPDATE pm_work_items SET status='SUBMITTED',holder_id=NULL,expires_at=NULL
                 WHERE project_id=$1 AND work_id=$2 AND version=$3 AND lease_epoch=$4
                   AND status='LEASED' AND holder_id=$5 AND expires_at>clock_timestamp()",
            )
            .bind(p)
            .bind(w)
            .bind(s.work_version)
            .bind(s.lease_epoch)
            .bind(actor)
            .execute(&mut *db)
            .await?;
            if changed.rows_affected() != 1 {
                return Err(conflict("stale_work_or_lease"));
            }
            let mut capability = work
                .try_get::<Option<String>, _>("auto_verify_capability")?
                .filter(|cap| !cap.trim().is_empty());
            // Only a new submission reaches this point. Any preflight failure
            // rolls back the lease transition together with the transaction.
            if let Some(spec) = work.try_get::<Option<Value>, _>("runner_spec")? {
                match verification(&spec, policy)? {
                    RunnerVerification::Manual => {
                        capability = capability.filter(|cap| cap.starts_with("lean4:"));
                    }
                    RunnerVerification::Automatic(check) => {
                        if !work.try_get::<bool, _>("enabled")? {
                            return Err(conflict("bench_paused"));
                        }
                        check
                            .check_delivery(p, &spec, capability.as_deref(), &s.content)
                            .map_err(Failure)?;
                    }
                    RunnerVerification::Legacy => {}
                }
            }
            let id: String = sqlx::query_scalar(
                "INSERT INTO pm_deliveries
                (project_id, work_id, author_id, request_id, version, lease_epoch, kind,
                 input_fingerprint, config_sha256, evidence_level, content, content_sha256)
                VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) RETURNING delivery_id",
            )
            .bind(p)
            .bind(w)
            .bind(actor)
            .bind(&s.request_id)
            .bind(s.work_version)
            .bind(s.lease_epoch)
            .bind(&s.kind)
            .bind(&s.input_fingerprint)
            .bind(&s.config_sha256)
            .bind(&s.evidence_level)
            .bind(&s.content)
            .bind(&digest)
            .fetch_one(&mut *db)
            .await?;
            let bench_id: String = work.try_get("bench_id")?;
            let manifest_version: String = work.try_get("manifest_version")?;
            if let Some(capability) = capability {
                sqlx::query(
                    "INSERT INTO pm_delivery_verifications (
                        project_id, delivery_id, work_id, work_version,
                        bench_id, manifest_version, delivery_kind, capability,
                        delivery_content_sha256
                     ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)
                     ON CONFLICT (project_id, delivery_id) DO NOTHING",
                )
                .bind(p)
                .bind(&id)
                .bind(w)
                .bind(s.work_version)
                .bind(&bench_id)
                .bind(&manifest_version)
                .bind(&s.kind)
                .bind(&capability)
                .bind(&digest)
                .execute(&mut *db)
                .await?;
            }
            event(db, p, w, actor, "delivery.submitted", Some(&id)).await?;
            id
        }
    };
    // Deliberately immutable: status and review details come from GET.
    Ok(
        json!({"project_id":p,"work_id":w,"work_version":s.work_version,"delivery_id":delivery_id,
        "version":s.work_version,"bench_id":work.try_get::<String,_>("bench_id")?,
        "manifest_version":work.try_get::<String,_>("manifest_version")?,
        "author_id":actor,"request_id":s.request_id,"lease_epoch":s.lease_epoch,
        "content_sha256":digest}),
    )
}

pub(super) async fn review(
    db: &mut PgConnection,
    p: &str,
    id: &str,
    actor: &str,
    r: &Review,
) -> DbResult<Value> {
    // Work is always locked before its delivery, including on the revision path.
    let w: String = sqlx::query_scalar(
        "SELECT w.work_id FROM pm_work_items w
        JOIN pm_deliveries d USING(project_id,work_id)
        WHERE d.project_id=$1 AND d.delivery_id=$2 FOR UPDATE OF w",
    )
    .bind(p)
    .bind(id)
    .fetch_one(&mut *db)
    .await?;
    let row = sqlx::query(
        "SELECT author_id,version,review_status,reviewer_id,review_note
        FROM pm_deliveries WHERE project_id=$1 AND delivery_id=$2 FOR UPDATE",
    )
    .bind(p)
    .bind(id)
    .fetch_one(&mut *db)
    .await?;
    if row.try_get::<String, _>("author_id")? == actor {
        return Err(forbidden("self_review_forbidden"));
    }
    if row.try_get::<i64, _>("version")? != r.version {
        return Err(conflict("delivery_version_changed"));
    }
    let decision = r.decision.as_str();
    let current: String = row.try_get("review_status")?;
    if current == "pending" {
        sqlx::query(
            "UPDATE pm_deliveries SET review_status=$3,reviewer_id=$4,review_note=$5
            WHERE project_id=$1 AND delivery_id=$2",
        )
        .bind(p)
        .bind(id)
        .bind(decision)
        .bind(actor)
        .bind(&r.note)
        .execute(&mut *db)
        .await?;
        let (kind, next, bump) = match r.decision {
            Decision::Accepted => ("delivery.accepted", "ACCEPTED", 0_i64),
            Decision::NeedsRevision => ("delivery.needs_revision", "OPEN", 1_i64),
        };
        event(db, p, &w, actor, kind, Some(id)).await?;
        let updated = sqlx::query(
            "UPDATE pm_work_items SET status=$4,version=version+$5
            WHERE project_id=$1 AND work_id=$2 AND version=$3 AND status='SUBMITTED'",
        )
        .bind(p)
        .bind(&w)
        .bind(r.version)
        .bind(next)
        .bind(bump)
        .execute(db)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(conflict("stale_review"));
        }
    } else if current != decision
        || row.try_get::<String, _>("reviewer_id")? != actor
        || row.try_get::<String, _>("review_note")? != r.note
    {
        return Err(conflict("delivery_already_reviewed"));
    }
    Ok(json!({"delivery_id":id,"version":r.version,"review_status":decision,"reviewer_id":actor}))
}

pub(super) async fn get(db: &mut PgConnection, p: &str, id: &str) -> DbResult<Value> {
    Ok(sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'project_id',d.project_id,'work_id',d.work_id,'bench_id',w.bench_id,
            'manifest_version',w.manifest_version,
            'verification_status',COALESCE(v.verification_status,'unverified'),
            'delivery_id',d.delivery_id,'version',d.version,'author_id',d.author_id,
            'request_id',d.request_id,'lease_epoch',d.lease_epoch,'kind',d.kind,
            'input_fingerprint',d.input_fingerprint,'config_sha256',d.config_sha256,
            'content',d.content,'content_sha256',d.content_sha256,'evidence_level',d.evidence_level,
            'review_status',d.review_status,'reviewer_id',d.reviewer_id,'review_note',d.review_note)
        || CASE
            WHEN w.spec->>'runner_verification' = 'manual' AND v.delivery_id IS NULL
                THEN jsonb_build_object('runner_verification','manual')
            WHEN w.spec->>'runner_verification' = 'automatic' AND v.capability NOT LIKE 'lean4:%'
                THEN jsonb_build_object('runner_verification','automatic',
                    'runner_dispatch_state',v.dispatch_state,'runner_outcome',v.outcome)
            ELSE '{}'::jsonb END
        FROM pm_deliveries d
        JOIN pm_work_items w USING(project_id,work_id)
        LEFT JOIN pm_delivery_verifications v
          ON (v.project_id,v.delivery_id)=(d.project_id,d.delivery_id)
        WHERE d.project_id=$1 AND d.delivery_id=$2",
    )
    .bind(p)
    .bind(id)
    .fetch_one(db)
    .await?)
}
