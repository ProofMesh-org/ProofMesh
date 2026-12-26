//! Project discovery (public projects plus member-visible projects). Filter in
//! SQL before taking one extra row for pagination. The last returned ID is
//! exclusive on the next request.
use super::{check_maintenance, work::dispatch_allowed, DbResult, PgRepositories};
use pm_domain::projects::ProjectPage;
use serde_json::{json, Value};
use sqlx::PgConnection;

pub(super) fn page(mut items: Vec<Value>, limit: u16, key: &str) -> Value {
    let next = if items.len() > usize::from(limit) {
        items.pop();
        items.last().map(|item| &item[key])
    } else {
        None
    };
    json!({"items":items, "next_after":next})
}

pub(super) async fn projects(
    repo: &PgRepositories,
    actor: Option<&str>,
    query: &ProjectPage,
) -> DbResult<Value> {
    let mut tx = repo.pool.begin_read_only().await?;
    check_maintenance(&mut tx).await?;
    let rows = sqlx::query_scalar(
        "SELECT jsonb_build_object(
             'project_id',project_id,'title',title,'owner_id',owner_id,'visibility',visibility)
         FROM pm_projects
         WHERE (visibility='public'
                OR ($1::text IS NOT NULL AND (owner_id=$1 OR $1=ANY(members))))
           AND ($2::text IS NULL OR project_id>$2)
         ORDER BY project_id LIMIT $3",
    )
    .bind(actor)
    .bind(query.after())
    .bind(i64::from(query.limit()) + 1)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(page(rows, query.limit(), "project_id"))
}

pub(super) async fn work(
    db: &mut PgConnection,
    project: &str,
    query: &ProjectPage,
    claimable_only: bool,
    draining: bool,
) -> DbResult<Value> {
    // Advisory only. The write path checks the policy after locking the work.
    let dispatch = !draining && dispatch_allowed(db).await?;
    let rows = sqlx::query_scalar(
        "SELECT to_jsonb(item) FROM (
            SELECT w.project_id,w.work_id,w.title,w.kind,w.bench_id,w.manifest_version,
                   w.version AS work_version,w.lease_epoch,b.enabled,
                   CASE WHEN w.expires_at<=statement_timestamp() THEN 'OPEN' ELSE w.status END AS status,
                   b.enabled AND $3 AND (w.status='OPEN' OR
                       (w.status='LEASED' AND w.expires_at<=statement_timestamp())) AS claimable,
                   d.delivery_id,w.source_delivery_id,w.source_version,
                   (SELECT coalesce(jsonb_agg(jsonb_build_object(
                        'delivery_id',s.source_delivery_id,'version',s.source_version)
                        ORDER BY s.source_delivery_id,s.source_version),'[]'::jsonb)
                    FROM pm_work_sources s
                    WHERE s.project_id=w.project_id AND s.work_id=w.work_id) AS sources,
                   COALESCE(v.verification_status,'unverified')::text AS verification_status
            FROM pm_work_items w
            JOIN pm_project_benches b USING(project_id,bench_id)
            LEFT JOIN pm_deliveries d ON (d.project_id,d.work_id,d.version)=(w.project_id,w.work_id,w.version)
            LEFT JOIN pm_delivery_verifications v ON (v.project_id,v.delivery_id)=(d.project_id,d.delivery_id)
            WHERE w.project_id=$1 AND ($2::text IS NULL OR w.work_id>$2)
         ) item
         WHERE NOT $4 OR item.claimable
         ORDER BY item.work_id LIMIT $5",
    )
    .bind(project)
    .bind(query.after())
    .bind(dispatch)
    .bind(claimable_only)
    .bind(i64::from(query.limit()) + 1)
    .fetch_all(db)
    .await?;
    Ok(page(rows, query.limit(), "work_id"))
}

pub(super) async fn deliveries(
    db: &mut PgConnection,
    project: &str,
    query: &ProjectPage,
    pending_only: bool,
) -> DbResult<Value> {
    // A reviewer may explicitly tag a revision. Keep the note out of the
    // list and match the reserved prefix literally ('_' is a LIKE wildcard).
    let rows = sqlx::query_scalar(
        "SELECT to_jsonb(item) FROM (
            SELECT d.project_id,d.delivery_id,d.work_id,d.version,w.bench_id,w.manifest_version,
                   d.kind,d.author_id,d.review_status,d.evidence_level,d.content_sha256,
                   CASE WHEN d.review_status='needs_revision'
                             AND (d.review_note='STATEMENT_FALSE'
                                  OR starts_with(d.review_note,'STATEMENT_FALSE:'))
                        THEN 'STATEMENT_FALSE' END AS review_failure_class,
                   d.version=w.version AS is_current,
                   COALESCE(v.verification_status,'unverified')::text AS verification_status
            FROM pm_deliveries d
            JOIN pm_work_items w USING(project_id,work_id)
            LEFT JOIN pm_delivery_verifications v
              ON (v.project_id,v.delivery_id)=(d.project_id,d.delivery_id)
            WHERE d.project_id=$1 AND ($2::text IS NULL OR d.delivery_id>$2)
              AND (NOT $3 OR (d.review_status='pending' AND d.version=w.version AND w.status='SUBMITTED'))
         ) item ORDER BY item.delivery_id LIMIT $4",
    )
    .bind(project)
    .bind(query.after())
    .bind(pending_only)
    .bind(i64::from(query.limit()) + 1)
    .fetch_all(db)
    .await?;
    Ok(page(rows, query.limit(), "delivery_id"))
}
