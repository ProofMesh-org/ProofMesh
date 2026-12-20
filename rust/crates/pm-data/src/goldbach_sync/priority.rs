//! Local priority reconciliation of a complete batch of validated public details.
use super::Checkpoint;
use crate::{DataError, PgPoolHandle};
use pm_domain::goldbach_sync::{Detail, ExternalState, Source, Tier, Update};
use sqlx::PgConnection;

pub(super) const GATEWAY_ORDER:&str="(EXISTS(SELECT FROM exploration_events e WHERE e.work_id=w.work_id AND e.kind='goldbach_issued')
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
    // A withdrawn verdict may leave a pre-retirement grace marker. Clearing
    // that marker alone cannot establish a working official lease.
    let requires_admission: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM task_notes n JOIN tasks t USING(task_id)
         WHERE n.task_id=$1 AND n.author_role='host' AND n.kind='goldbach_created'
         AND t.status='GOLDBACH_STANDBY' AND EXISTS(SELECT FROM task_notes r
         WHERE r.task_id=n.task_id AND r.author_role='host' AND r.kind='goldbach_reopened'
         AND NOT EXISTS(SELECT FROM task_notes s WHERE s.task_id=n.task_id
         AND s.author_role='host' AND s.kind='goldbach_focus_selected' AND s.note_id>r.note_id)))",
    )
    .bind(id)
    .fetch_one(&mut *db)
    .await?;
    if requires_admission {
        return Ok(());
    }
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
    let reopened_nodes: Vec<String> = sqlx::query_scalar(
        "UPDATE nodes SET status='OPEN',claimed_by=NULL,lease_expires_at=NULL,\
         initial_activity_deadline_at=NULL,session_deadline_at=NULL,\
         max_verify_attempts=NULL,token_budget=NULL,verify_attempts_used=0 \
         WHERE task_id=$1 AND status='LEASED' RETURNING node_id",
    )
    .bind(id)
    .fetch_all(&mut *db)
    .await?;
    crate::summary_changes::touch_node_summary_changes(db, &reopened_nodes).await?;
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

const ROTATION: &str = "goldbach_host_priority_rotation";

/// A read-only choice of tasks. Dropping this value leaves both cursors unchanged.
pub struct Batch {
    checkpoint: Checkpoint,
    ids: Vec<String>,
    rotation: Option<String>,
}
impl Batch {
    pub fn checkpoint(&self) -> &Checkpoint {
        &self.checkpoint
    }
    pub fn ids(&self) -> &[String] {
        &self.ids
    }
    /// Keep the highest-ranked tasks and reserve the final slot for a cyclic
    /// scan in task ID order. The cursor survives removal of the previous ID.
    pub async fn plan(pool: &PgPoolHandle, now: f64, limit: u16) -> Result<Self, DataError> {
        let mut tx = pool.begin_read_only().await?;
        let checkpoint = Checkpoint::load(&mut tx, Source::Host).await?;
        if now < checkpoint.progress.retry_after {
            return Err(DataError::Conflict("priority sync deferred".into()));
        }
        let ranked = super::priority_tasks(&mut tx, now, limit).await?;
        let mut ids: Vec<_> = ranked.into_iter().map(|row| row.task_id).collect();
        let mut rotation = None;
        if ids.len() == usize::from(limit.clamp(1, 256)) {
            let last = ids.pop().unwrap();
            let cursor: Option<String> = sqlx::query_scalar(
                "SELECT value::jsonb->>'after' FROM runtime_settings WHERE name=$1",
            )
            .bind(ROTATION)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
            let sql = format!(
                "SELECT task_id FROM ({}) eligible WHERE NOT (task_id=ANY($2::text[]))
                ORDER BY (task_id>$3) DESC,task_id LIMIT 1",
                super::ELIGIBLE
            );
            // Retain the old top-N selection on the first round, even when
            // migrating a scheduler that has run many times without rotation.
            let chosen = if let Some(cursor) = cursor {
                sqlx::query_scalar::<_, String>(&sql)
                    .bind(now)
                    .bind(&ids)
                    .bind(cursor)
                    .fetch_one(&mut *tx)
                    .await?
            } else {
                last
            };
            rotation = Some(chosen.clone());
            ids.push(chosen);
        }
        tx.commit().await?;
        Ok(Self {
            checkpoint,
            ids,
            rotation,
        })
    }
    pub async fn apply(
        self,
        pool: &PgPoolHandle,
        details: Vec<Detail>,
        now: f64,
    ) -> Result<Checkpoint, DataError> {
        let mut expected = self.ids;
        expected.sort();
        let mut received: Vec<_> = details.iter().map(|d| d.task_id.as_str()).collect();
        received.sort();
        if expected != received {
            return Err(DataError::Conflict("incomplete priority scan".into()));
        }
        apply(
            pool,
            self.checkpoint,
            details,
            now,
            self.rotation,
            Tier::Priority,
        )
        .await
    }
    /// Rate limits never consume the reserved slot or mark the batch as finished.
    pub async fn defer(self, pool: &PgPoolHandle, until: f64) -> Result<Checkpoint, DataError> {
        self.checkpoint
            .commit(
                pool.begin_read_write().await?,
                Update::RateLimited { until },
            )
            .await
    }
}

/// Fetch details outside this transaction. Lock tasks in a deterministic order,
/// recheck the frozen contract and commit the Host cursor exactly once.
pub async fn reconcile(
    pool: &PgPoolHandle,
    checkpoint: Checkpoint,
    details: Vec<Detail>,
    now: f64,
) -> Result<Checkpoint, DataError> {
    apply(pool, checkpoint, details, now, None, Tier::Priority).await
}
pub(super) async fn apply(
    pool: &PgPoolHandle,
    checkpoint: Checkpoint,
    mut details: Vec<Detail>,
    now: f64,
    rotation: Option<String>,
    tier: Tier,
) -> Result<Checkpoint, DataError> {
    if checkpoint.source != Source::Host
        || (tier == Tier::Priority && details.len() > 256)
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
    // Planner writes lock nodes or proposals before checking the task policy.
    // Lock the entire retiring batch before any task row, since one dispatch
    // can span several tasks. A currently open node can be leased concurrently.
    let retiring: Vec<_> = details
        .iter()
        .filter(|detail| detail.state == ExternalState::Solved)
        .map(|detail| detail.task_id.as_str())
        .collect();
    if !retiring.is_empty() {
        sqlx::query(
            "SELECT 1 FROM nodes n JOIN tasks t USING (task_id)
             WHERE n.task_id = ANY($1) AND t.status <> 'GOLDBACH_PROVED'
             ORDER BY n.node_id FOR UPDATE OF n",
        )
        .bind(&retiring)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "SELECT 1 FROM replan_proposals p JOIN tasks t USING (task_id)
             WHERE p.task_id = ANY($1) AND t.status <> 'GOLDBACH_PROVED'
             AND p.status = 'PENDING' ORDER BY p.proposal_id FOR UPDATE OF p",
        )
        .bind(&retiring)
        .execute(&mut *tx)
        .await?;
    }
    let (mut pauses, mut retirements) = (0, 0);
    let mut transitions = Vec::new();
    for detail in &details {
        let id = &detail.task_id;
        if id.len() > 200 || !pm_domain::is_goldbach_gap_id(id) {
            return Err(DataError::Conflict("invalid priority task ID".into()));
        }
        let status:Option<String>=sqlx::query_scalar("SELECT status FROM tasks WHERE task_id=$1 AND module_name=$2 AND frozen_statement=$3 FOR NO KEY UPDATE")
            .bind(id).bind(&detail.module).bind(&detail.statement).fetch_optional(&mut *tx).await?;
        let status = status.ok_or_else(|| DataError::Conflict("frozen task changed".into()))?;
        if status == "GOLDBACH_PROVED" {
            if tier == Tier::Priority
                || matches!(detail.state, ExternalState::Solved | ExternalState::Unknown)
            {
                continue;
            }
            super::catalogue::restore(&mut tx, id, now).await?;
        } else if !matches!(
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
        if tracing::event_enabled!(target: pm_domain::CHECKPOINT_TARGET, tracing::Level::INFO) {
            let after: String = sqlx::query_scalar("SELECT status FROM tasks WHERE task_id=$1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
            if after != status {
                transitions.push((id, status, after));
            }
        }
    }
    if let Some(after) = rotation {
        sqlx::query("INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1)
            ON CONFLICT(name) DO UPDATE SET value=EXCLUDED.value,version=runtime_settings.version+1")
            .bind(ROTATION).bind(serde_json::json!({"after":after}).to_string()).execute(&mut *tx).await?;
    }
    let committed = checkpoint
        .commit(
            tx,
            Update::Finished {
                tier,
                at: now,
                checked: details.len() as u64,
                grace_pauses: if tier == Tier::Priority { pauses } else { 0 },
                retirements,
            },
        )
        .await?;
    // Only publish actual task transitions once the version fence has committed.
    for (id, before, after) in transitions {
        let mut event =
            pm_domain::CheckpointEvent::new("sync", "goldbach_sync", "gb.sync.task.committed")
                .request_id(operation_id(tier, committed.version()))
                .task_id(Some(id.as_str()))
                .transition(Some(before), Some(after));
        event.service = "goldbach-sync".into();
        tracing::info!(target: pm_domain::CHECKPOINT_TARGET, checkpoint_json = %event.to_json_line());
    }
    Ok(committed)
}

pub fn operation_id(tier: Tier, version: i64) -> String {
    let name = match tier {
        Tier::Full => "full",
        Tier::Priority => "priority",
    };
    format!("goldbach-host-{version}-{name}")
}
