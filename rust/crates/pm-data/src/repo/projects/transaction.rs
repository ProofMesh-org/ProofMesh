use super::{
    catalog::{bind, inspect},
    check_maintenance, conflict, delivery, dispatch_guard, forbidden, knowledge, list, settlement,
    work, DbResult, PgRepositories,
};
use pm_domain::projects::ProjectAction;
use serde_json::{json, Value};
use std::time::Duration;

pub(super) async fn execute(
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
                } => list::work(&mut tx, project, page, *claimable_only).await?,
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
            Claim(id, c) => work::claim(&mut tx, project, id, actor, c, ttl).await?,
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
