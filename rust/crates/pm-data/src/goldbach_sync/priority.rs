//! Local priority reconciliation of a complete batch of validated public details.
use super::Checkpoint;
use crate::{DataError, PgPoolHandle};
use pm_domain::goldbach_sync::{Detail, ExternalState, Source, Tier, Update};
use sqlx::PgConnection;

const GATEWAY_ORDER:&str="(EXISTS(SELECT FROM exploration_events e WHERE e.work_id=w.work_id AND e.kind='goldbach_issued')
    OR (w.planner_agent='goldbach-gateway:auto' AND w.delegated_by<>'goldbach-gateway'))";

async fn note(
    db: &mut PgConnection,
    id: &str,
    kind: &str,
    content: &str,
    at: f64,
) -> Result<bool, DataError> {
    let result=sqlx::query("INSERT INTO task_notes(task_id,author_member,author_role,authority,kind,content,created_at)
        SELECT $1,'goldbach-gateway:auto','host','authoritative',$2,$3,$4
        WHERE $2='goldbach_retired_from' OR NOT EXISTS(SELECT FROM task_notes WHERE task_id=$1 AND author_role='host' AND kind=$2)")
        .bind(id).bind(kind).bind(content).bind(at).execute(db).await?;
    Ok(result.rows_affected() == 1)
}
async fn pause(db: &mut PgConnection, id: &str, reason: &str, at: f64) -> Result<bool, DataError> {
    sqlx::query("DELETE FROM task_notes WHERE task_id=$1 AND author_role='host' AND kind='goldbach_focus_selected'").bind(id).execute(&mut *db).await?;
    let mut changed = note(
        db,
        id,
        "goldbach_grace_period",
        &format!("Goldbach task paused ({reason})."),
        at,
    )
    .await?;
    changed |= note(
        db,
        id,
        "goldbach_focus_paused",
        "Goldbach focus dispatch is paused.",
        at,
    )
    .await?;
    changed |= sqlx::query(
        "UPDATE tasks SET status='GOLDBACH_STANDBY' WHERE task_id=$1 AND status='ACTIVE'",
    )
    .bind(id)
    .execute(&mut *db)
    .await?
    .rows_affected()
        > 0;
    let query=format!("WITH paused AS (UPDATE explorations w SET status='FOCUS_PAUSED',expires_at=$2
        WHERE task_id=$1 AND {GATEWAY_ORDER} AND status IN ('OPEN','LEASED','BUDGET_EXHAUSTED') RETURNING work_id,epoch),
        grants AS (UPDATE exploration_grants g SET handoff_until=LEAST(handoff_until,$3)
            FROM paused p WHERE g.work_id=p.work_id AND g.epoch=p.epoch)
        SELECT EXISTS(SELECT FROM paused)");
    changed |= sqlx::query_scalar::<_, bool>(&query)
        .bind(id)
        .bind(at)
        .bind(at + 300.)
        .fetch_one(db)
        .await?;
    Ok(changed)
}
async fn reopen(db: &mut PgConnection, id: &str) -> Result<(), DataError> {
    let enabled=sqlx::query_scalar::<_,bool>("SELECT jsonb_typeof(value::jsonb)='object' AND COALESCE(value::jsonb->'enabled','true'::jsonb)='true'::jsonb FROM runtime_settings WHERE name='policy' FOR SHARE").fetch_optional(&mut *db).await?.unwrap_or(true);
    if !enabled {
        return Ok(());
    }
    if sqlx::query("DELETE FROM task_notes WHERE task_id=$1 AND author_role='host' AND kind='goldbach_grace_period'").bind(id).execute(&mut *db).await?.rows_affected()==0{return Ok(());}
    sqlx::query("DELETE FROM task_notes WHERE task_id=$1 AND author_role='host' AND kind='goldbach_focus_paused'").bind(id).execute(&mut *db).await?;
    sqlx::query("UPDATE tasks SET status='ACTIVE' WHERE task_id=$1 AND status='GOLDBACH_STANDBY'")
        .bind(id)
        .execute(&mut *db)
        .await?;
    sqlx::query(&format!("UPDATE explorations w SET status='OPEN' WHERE task_id=$1 AND {GATEWAY_ORDER} AND status='FOCUS_PAUSED'"))
        .bind(id).execute(db).await?;
    Ok(())
}
async fn retire(db: &mut PgConnection, id: &str, prior: &str, at: f64) -> Result<(), DataError> {
    note(db, id, "goldbach_retired_from", prior, at).await?;
    sqlx::query("UPDATE tasks SET status='GOLDBACH_PROVED' WHERE task_id=$1")
        .bind(id)
        .execute(&mut *db)
        .await?;
    sqlx::query("UPDATE contribution_sessions SET outcome='GOLDBACH_PROVED',ended_at=$2,
        active_seconds=GREATEST(0.0,last_activity_at-started_at) WHERE task_id=$1 AND outcome='ACTIVE'").bind(id).bind(at).execute(&mut *db).await?;
    sqlx::query("UPDATE nodes SET status='OPEN',claimed_by=NULL,lease_expires_at=NULL WHERE task_id=$1 AND status='LEASED'").bind(id).execute(&mut *db).await?;
    sqlx::query("UPDATE nodes SET claimed_by=NULL,lease_expires_at=NULL WHERE task_id=$1 AND claimed_by ~ '^replan/' AND status<>'LEASED'").bind(id).execute(&mut *db).await?;
    sqlx::query(
        "UPDATE exploration_grants SET handoff_until=LEAST(handoff_until,$2) WHERE work_id IN
        (SELECT work_id FROM explorations WHERE task_id=$1)",
    )
    .bind(id)
    .bind(at + 300.)
    .execute(&mut *db)
    .await?;
    sqlx::query("WITH stopped AS (UPDATE explorations SET status='GOLDBACH_PROVED' WHERE task_id=$1
        AND status IN ('OPEN','LEASED','CANDIDATE','BUDGET_EXHAUSTED','FOCUS_PAUSED') RETURNING work_id,epoch)
        INSERT INTO exploration_events(work_id,operator,agent,epoch,kind,content,created_at)
        SELECT work_id,'goldbach-gateway:auto','host',epoch,'stopped','Proved on Goldbach',$2 FROM stopped").bind(id).bind(at).execute(&mut *db).await?;
    sqlx::query(
        "UPDATE replan_proposals SET status='SUPERSEDED' WHERE task_id=$1 AND status='PENDING'",
    )
    .bind(id)
    .execute(&mut *db)
    .await?;
    sqlx::query("UPDATE certificate_jobs SET status='FAILED',diagnostic='Proved on Goldbach' WHERE task_id=$1 AND status IN ('QUEUED','CLAIMED')").bind(id).execute(db).await?;
    Ok(())
}

/// Fetch details outside this transaction. Lock tasks in a deterministic order,
/// recheck the frozen contract and commit the Host cursor exactly once.
pub async fn reconcile(
    pool: &PgPoolHandle,
    checkpoint: Checkpoint,
    mut details: Vec<Detail>,
    now: f64,
) -> Result<Checkpoint, DataError> {
    if checkpoint.source != Source::Host
        || details.len() > 256
        || !now.is_finite()
        || now < 0.
        || checkpoint.progress.retry_after > now
    {
        return Err(DataError::Conflict("invalid priority batch".into()));
    }
    details.sort_by(|a, b| a.task_id.cmp(&b.task_id));
    if details.windows(2).any(|w| w[0].task_id == w[1].task_id) {
        return Err(DataError::Conflict("duplicate priority task".into()));
    }
    let mut tx = pool.begin_read_write().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext(current_schema()))")
        .execute(&mut *tx)
        .await?;
    let (mut pauses, mut retirements) = (0, 0);
    for detail in &details {
        let id = &detail.task_id;
        if id.len() > 200 || !pm_domain::is_goldbach_gap_id(id) {
            return Err(DataError::Conflict("invalid priority task ID".into()));
        }
        let status:Option<String>=sqlx::query_scalar("SELECT status FROM tasks WHERE task_id=$1 AND module_name=$2 AND frozen_statement=$3 FOR NO KEY UPDATE")
            .bind(id).bind(&detail.module).bind(&detail.statement).fetch_optional(&mut *tx).await?;
        let status = status.ok_or_else(|| DataError::Conflict("frozen task changed".into()))?;
        if status == "GOLDBACH_PROVED" {
            continue;
        }
        if !matches!(
            status.as_str(),
            "ACTIVE" | "GOLDBACH_STANDBY" | "MERGED" | "PREFLIGHT_PASSED"
        ) {
            return Err(DataError::Conflict("priority task status changed".into()));
        }
        match detail.state {
            ExternalState::Solved => {
                retire(&mut tx, id, &status, now).await?;
                retirements += 1;
            }
            ExternalState::Open => reopen(&mut tx, id).await?,
            ExternalState::Unknown => {}
            state => {
                let reason = match state {
                    ExternalState::Grace => "grace_period",
                    ExternalState::Review => "answer_review",
                    _ => "claims_closed",
                };
                if pause(&mut tx, id, reason, now).await? {
                    pauses += 1;
                }
            }
        }
    }
    checkpoint
        .commit(
            tx,
            Update::Finished {
                tier: Tier::Priority,
                at: now,
                checked: details.len() as u64,
                grace_pauses: pauses,
                retirements,
            },
        )
        .await
}
