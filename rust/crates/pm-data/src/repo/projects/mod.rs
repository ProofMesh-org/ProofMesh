//! Project-scoped storage. Each operation holds one connection through commit.
//! The member list is fixed at project creation. Only the owner can replace
//! bindings. Project membership never follows a bench into a different project.
mod delivery;
mod knowledge;
mod list;
mod runner;
mod settlement;
mod work;

pub use runner::ProjectRunnerPreflight;

use super::{cluster, PgRepositories};
use crate::DataError;
use async_trait::async_trait;
use pm_domain::{
    projects::{Binding, ProjectAction, ProjectPage},
    DomainError,
};
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};
use std::time::Duration;

#[async_trait]
pub trait ProjectRepository: Send + Sync {
    async fn list_projects(
        &self,
        actor: Option<&str>,
        page: &ProjectPage,
    ) -> Result<Value, DomainError>;

    async fn project_action(
        &self,
        project: &str,
        actor: Option<&str>,
        action: &ProjectAction,
        lease_ttl: Duration,
        guard_ttl: Option<Duration>,
    ) -> Result<Value, DomainError>;
}

struct Failure(DomainError);
type DbResult<T> = Result<T, Failure>;

fn missing() -> Failure {
    Failure(DomainError::NotFound("project_resource_not_found".into()))
}
fn conflict(code: &str) -> Failure {
    Failure(DomainError::Conflict(code.into()))
}
fn forbidden(code: &str) -> Failure {
    Failure(DomainError::Forbidden(code.into()))
}

impl From<DataError> for Failure {
    fn from(error: DataError) -> Self {
        match error {
            DataError::Unavailable(_) | DataError::PoolTimeout(_) => Self(
                DomainError::ServiceUnavailable("project_store_unavailable".into()),
            ),
            _ => Self(DomainError::Internal("internal_error".into())),
        }
    }
}

impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Self {
        if matches!(error, sqlx::Error::RowNotFound) {
            return missing();
        }
        if let Some(db) = error.as_database_error() {
            if db.code().as_deref() == Some("55000") && db.message() == "dispatch_guard_active" {
                return conflict("dispatch_guard_active");
            }
            if db.code().as_deref() == Some("P0001") && db.message().contains("reversal") {
                return conflict("invalid_settlement_reversal");
            }
            match db.code().as_deref() {
                Some("23505" | "40001" | "40P01") => return conflict("concurrent_change"),
                Some("22P02" | "22P05" | "22003") => {
                    return Self(DomainError::BadRequest("invalid_project_json".into()))
                }
                _ => {}
            }
        }
        // Do not send database text, which may contain submitted content,
        // to the shared checkpoint log or the HTTP response.
        let code = error.as_database_error().and_then(|e| e.code());
        tracing::error!(?code, "project storage failure");
        if crate::error::is_unavailable_sqlstate(code.as_deref())
            || matches!(
                error,
                sqlx::Error::PoolClosed
                    | sqlx::Error::PoolTimedOut
                    | sqlx::Error::Io(_)
                    | sqlx::Error::Tls(_)
            )
        {
            Self(DomainError::ServiceUnavailable(
                "project_store_unavailable".into(),
            ))
        } else {
            Self(DomainError::Internal("internal_error".into()))
        }
    }
}

#[async_trait]
impl ProjectRepository for PgRepositories {
    async fn list_projects(
        &self,
        actor: Option<&str>,
        page: &ProjectPage,
    ) -> Result<Value, DomainError> {
        list::projects(self, actor, page).await.map_err(|e| e.0)
    }

    async fn project_action(
        &self,
        project: &str,
        actor: Option<&str>,
        action: &ProjectAction,
        lease_ttl: Duration,
        guard_ttl: Option<Duration>,
    ) -> Result<Value, DomainError> {
        execute(self, project, actor, action, lease_ttl, guard_ttl)
            .await
            .map_err(|e| e.0)
    }
}

async fn check_maintenance(db: &mut PgConnection) -> DbResult<()> {
    if cluster::maintenance(db).await?.enabled {
        return Err(Failure(DomainError::ServiceUnavailable(
            "host_maintenance".into(),
        )));
    }
    Ok(())
}

async fn execute(
    repo: &PgRepositories,
    project: &str,
    actor: Option<&str>,
    action: &ProjectAction,
    ttl: Duration,
    guard_ttl: Option<Duration>,
) -> DbResult<Value> {
    use ProjectAction::*;
    let read_only = action.is_read();
    let mut tx = if read_only {
        repo.pool.begin_read_only().await?
    } else {
        repo.pool.begin_read_write().await?
    };
    if !matches!(action, ForceReleaseDispatchGuard { .. }) {
        check_maintenance(&mut tx).await?;
    }
    let result = if read_only {
        if matches!(action, Roster) {
            // `GET /roster` exposes member GitHub IDs/logins and is gated to
            // host admins in `pm-service` / `pm-router`. Host admins (including
            // unnamed service tokens mapped to `"host_admin"`) may inspect any
            // existing project's roster even when not listed as a member; still
            // require a non-empty actor and verify the target project exists.
            let _actor = actor
                .filter(|id| !id.is_empty())
                .ok_or_else(|| forbidden("named_member_required"))?;
            sqlx::query_scalar::<_, String>(
                "SELECT project_id FROM pm_projects WHERE project_id=$1",
            )
            .bind(project)
            .fetch_one(&mut *tx)
            .await?;
            settlement::roster(&mut tx, project).await?
        } else {
            // Public projects allow read-only browsing; keep private non-members
            // and unknown projects indistinguishable.
            sqlx::query_scalar::<_, String>(
                "SELECT project_id FROM pm_projects
                 WHERE project_id=$1
                   AND (visibility='public'
                        OR ($2::text IS NOT NULL AND (owner_id=$2 OR $2=ANY(members))))",
            )
            .bind(project)
            .bind(actor)
            .fetch_one(&mut *tx)
            .await?;
            match action {
                Inspect => inspect(&mut tx, project).await?,
                ListWork {
                    page,
                    claimable_only,
                } => list::work(&mut tx, project, page, *claimable_only, repo.draining()).await?,
                Work(id) => work::get(&mut tx, project, id).await?,
                ListDeliveries { page, pending_only } => {
                    list::deliveries(&mut tx, project, page, *pending_only).await?
                }
                Delivery(id) => delivery::get(&mut tx, project, id).await?,
                ListKnowledge {
                    page,
                    kind,
                    tag,
                    query,
                } => {
                    knowledge::list(
                        &mut tx,
                        project,
                        page,
                        kind.as_deref(),
                        tag.as_deref(),
                        query.as_deref(),
                    )
                    .await?
                }
                Knowledge(id) => knowledge::get(&mut tx, project, id).await?,
                _ => unreachable!("handled in write or roster branch"),
            }
        }
    } else {
        let actor = actor
            .filter(|id| !id.is_empty())
            .ok_or_else(|| forbidden("named_member_required"))?;
        if matches!(
            action,
            ForceReleaseDispatchGuard { .. } | RecordSettlement(..)
        ) {
            // Host admins (gated in `pm-service` / `pm-router`, including
            // unnamed host tokens mapped to `"host_admin"`) may force-release
            // dispatch guards or settle a project's members even when not a
            // project member; still verify the target project exists.
            sqlx::query_scalar::<_, String>(
                "SELECT project_id FROM pm_projects WHERE project_id=$1",
            )
            .bind(project)
            .fetch_one(&mut *tx)
            .await?;
        } else if !matches!(action, Create { .. }) {
            // Public visibility never grants write access. Keep non-members
            // and unknown projects indistinguishable.
            let owner: String = sqlx::query_scalar(
                "SELECT owner_id FROM pm_projects
                 WHERE project_id=$1 AND (owner_id=$2 OR $2=ANY(members))",
            )
            .bind(project)
            .bind(actor)
            .fetch_one(&mut *tx)
            .await?;
            if matches!(
                action,
                Bind(..) | DispatchGuard(..) | ReleaseDispatchGuard(..)
            ) && !owner.eq_ignore_ascii_case(actor)
            {
                return Err(forbidden("project_owner_required"));
            }
        }
        match action {
            Create {
                title,
                members,
                visibility,
            } => {
                let visibility = visibility.as_str();
                let inserted = sqlx::query(
                    "INSERT INTO pm_projects(project_id,title,owner_id,members,visibility)
                    VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
                )
                .bind(project)
                .bind(title)
                .bind(actor)
                .bind(members)
                .bind(visibility)
                .execute(&mut *tx)
                .await?;
                if inserted.rows_affected() == 0 {
                    return Err(conflict("project_exists"));
                }
                json!({"project_id":project,"owner_id":actor,"visibility":visibility})
            }
            Bind(bench, args) => bind(&mut tx, project, bench, args).await?,
            CreateWork(input) => {
                work::create(
                    &mut tx,
                    project,
                    actor,
                    input,
                    repo.runner_preflight.as_deref(),
                )
                .await?
            }
            Claim(id, c) => work::claim(repo, &mut tx, project, id, actor, c, ttl).await?,
            Submit(id, s) => {
                delivery::submit(
                    &mut tx,
                    project,
                    id,
                    actor,
                    s,
                    repo.runner_preflight.as_deref(),
                )
                .await?
            }
            Review(id, r) => delivery::review(&mut tx, project, id, actor, r).await?,
            DispatchGuard(work_id, g) => {
                dispatch_guard::acquire(&mut tx, project, work_id, g, guard_ttl).await?
            }
            ReleaseDispatchGuard(work_id, guard_id) => {
                dispatch_guard::release(&mut tx, project, work_id, guard_id).await?
            }
            ForceReleaseDispatchGuard {
                work_id,
                guard_id,
                reason,
            } => {
                dispatch_guard::force_release(
                    &mut tx,
                    project,
                    work_id,
                    guard_id.as_deref(),
                    actor,
                    reason,
                )
                .await?
            }
            RecordKnowledge(entry) => knowledge::record(&mut tx, project, actor, entry).await?,
            RecordSettlement(ev) => settlement::record(&mut tx, project, ev).await?,
            _ => unreachable!("handled in read branch"),
        }
    };
    tx.commit().await?;
    Ok(result)
}

mod dispatch_guard;

async fn inspect(db: &mut PgConnection, p: &str) -> DbResult<Value> {
    let row = sqlx::query("SELECT owner_id,title,visibility FROM pm_projects WHERE project_id=$1")
        .bind(p)
        .fetch_one(&mut *db)
        .await?;
    let benches: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('bench_id',b.bench_id,'enabled',b.enabled,
            'revision',b.revision,'manifest_version',b.manifest_version,'manifest',m.manifest)
         FROM pm_project_benches b JOIN pm_bench_manifests m
           ON (m.project_id,m.bench_id,m.version)=(b.project_id,b.bench_id,b.manifest_version)
         WHERE b.project_id=$1 ORDER BY b.bench_id",
    )
    .bind(p)
    .fetch_all(db)
    .await?;
    Ok(json!({
        "project_id": p,
        "title": row.try_get::<String, _>("title")?,
        "owner_id": row.try_get::<String, _>("owner_id")?,
        "visibility": row.try_get::<String, _>("visibility")?,
        "benches": benches,
    }))
}

async fn bind(db: &mut PgConnection, p: &str, bench: &str, b: &Binding) -> DbResult<Value> {
    // Serialize catalog edits (including two initial inserts) only. Work on
    // unrelated bindings doesn't lock this row.
    sqlx::query("SELECT FROM pm_projects WHERE project_id=$1 FOR UPDATE")
        .bind(p)
        .fetch_one(&mut *db)
        .await?;
    let old: Option<(i64, String)> = sqlx::query_as(
        "SELECT revision,manifest_version FROM pm_project_benches
         WHERE project_id=$1 AND bench_id=$2 FOR UPDATE",
    )
    .bind(p)
    .bind(bench)
    .fetch_optional(&mut *db)
    .await?;
    if old.as_ref().map_or(0, |o| o.0) != b.expected_revision {
        return Err(conflict("binding_revision_changed"));
    }
    if old.is_none() {
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pm_project_benches WHERE project_id=$1")
                .bind(p)
                .fetch_one(&mut *db)
                .await?;
        if count >= 32 {
            return Err(conflict("project_bench_limit"));
        }
    }
    let version = if let Some(m) = &b.manifest {
        let manifest = json!(m);
        sqlx::query(
            "INSERT INTO pm_bench_manifests(project_id,bench_id,version,manifest)
            VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING",
        )
        .bind(p)
        .bind(bench)
        .bind(&m.version)
        .bind(&manifest)
        .execute(&mut *db)
        .await?;
        let same: bool = sqlx::query_scalar(
            "SELECT manifest=$4 FROM pm_bench_manifests
            WHERE project_id=$1 AND bench_id=$2 AND version=$3",
        )
        .bind(p)
        .bind(bench)
        .bind(&m.version)
        .bind(&manifest)
        .fetch_one(&mut *db)
        .await?;
        if !same {
            return Err(conflict("manifest_version_immutable"));
        }
        &m.version
    } else {
        &old.as_ref().ok_or_else(missing)?.1
    };
    let revision: i64 = sqlx::query_scalar(
        "INSERT INTO pm_project_benches(project_id,bench_id,manifest_version,enabled,revision)
         VALUES ($1,$2,$3,$4,1) ON CONFLICT (project_id,bench_id) DO UPDATE
            SET manifest_version=EXCLUDED.manifest_version,enabled=EXCLUDED.enabled,
                revision=pm_project_benches.revision+1 RETURNING revision",
    )
    .bind(p)
    .bind(bench)
    .bind(version)
    .bind(b.enabled)
    .fetch_one(db)
    .await?;
    Ok(
        json!({"project_id":p,"bench_id":bench,"revision":revision,"enabled":b.enabled,"manifest_version":version}),
    )
}

// All mutations append their timeline entry in the same transaction.
async fn event(
    db: &mut PgConnection,
    p: &str,
    w: &str,
    actor: &str,
    kind: &str,
    delivery: Option<&str>,
) -> DbResult<()> {
    sqlx::query(
        "INSERT INTO pm_work_events
        (project_id,work_id,actor_id,event_kind,work_version,lease_epoch,delivery_id)
        SELECT project_id,work_id,$3,$4,version,lease_epoch,$5 FROM pm_work_items
        WHERE project_id=$1 AND work_id=$2",
    )
    .bind(p)
    .bind(w)
    .bind(actor)
    .bind(kind)
    .bind(delivery)
    .execute(db)
    .await?;
    Ok(())
}
