use crate::{DataError, PgRepositories};
use pm_domain::{
    FailureHistoryEntry, FailureHistoryPage, ListFailureHistoryQuery, OverviewNegativeCacheRecord,
    TaskFailureClassRecord,
};
use sqlx::Row;

pub(super) async fn current_failures(
    db: &mut sqlx::PgConnection,
    task_id: &str,
    now: f64,
) -> Result<Vec<TaskFailureClassRecord>, DataError> {
    crate::repo::list(
        db,
        sqlx::query(crate::repo::tasks::FAILURE_HISTORY)
            .bind([task_id].as_slice())
            .bind(now),
    )
    .await
}

pub(super) fn decode_negative_cache(
    row: &sqlx::postgres::PgRow,
) -> Result<OverviewNegativeCacheRecord, DataError> {
    Ok(OverviewNegativeCacheRecord {
        id: row.try_get("id")?,
        node_id: row.try_get("node_id")?,
        version: row.try_get("version")?,
        failure_class: row.try_get("failure_class")?,
        strategy_fingerprint: row.try_get("strategy_fingerprint")?,
        tried_approach: row.try_get("tried_approach")?,
        lean_error_digest: row.try_get("lean_error_digest")?,
        verifiable_fact: row.try_get("verifiable_fact")?,
        recommended_action: row.try_get("recommended_action")?,
        member_key: row.try_get("member_key")?,
        model_family: row.try_get("model_family")?,
        compiler_fact: row.try_get("compiler_fact")?,
        compiler_digest: row.try_get("compiler_digest")?,
        count_counterexample: row.try_get("count_counterexample")?,
    })
}

pub(in crate::repo::nodes) async fn list_failure_history(
    repo: &PgRepositories,
    query: &ListFailureHistoryQuery,
    now: f64,
) -> Result<FailureHistoryPage, DataError> {
    // Scope checks, node versions, evidence and the compatibility summary share one snapshot.
    let mut tx = repo.pool.begin_read_only().await?;
    let (exists, owner): (bool, Option<String>) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM tasks WHERE task_id = $1),
                (SELECT task_id FROM nodes WHERE node_id = $2)",
    )
    .bind(&query.task_id)
    .bind(&query.node_id)
    .fetch_one(&mut *tx)
    .await?;
    if !exists {
        return Err(DataError::NotFound(format!("task {}", query.task_id)));
    }
    if let Some(node_id) = &query.node_id {
        let owner = owner.ok_or_else(|| DataError::NotFound(format!("node {node_id}")))?;
        if owner != query.task_id {
            return Err(DataError::Conflict("node belongs to another task".into()));
        }
    }
    // Keep prior versions and PRUNED nodes. Filter raw fingerprints before display cleaning.
    let rows = sqlx::query(
        "SELECT c.id, c.node_id, c.version, n.version AS current_version, c.failure_class,
                c.strategy_fingerprint, c.tried_approach, c.lean_error_digest, c.verifiable_fact,
                c.recommended_action, c.member_key, c.model_family, c.compiler_fact,
                c.compiler_digest, c.count_counterexample
         FROM negative_cache c JOIN nodes n ON n.node_id = c.node_id
         WHERE n.task_id = $1
           AND ($2::text IS NULL OR c.node_id = $2)
           AND ($3::bigint IS NULL OR c.version = $3)
           AND ($4::text IS NULL OR c.failure_class = $4)
           AND ($5::text IS NULL OR c.strategy_fingerprint = $5)
           AND ($6::bigint IS NULL OR c.id < $6)
         ORDER BY c.id DESC LIMIT $7",
    )
    .bind(&query.task_id)
    .bind(&query.node_id)
    .bind(query.version)
    .bind(&query.failure_class)
    .bind(&query.strategy_fingerprint)
    .bind(query.before_id)
    .bind(i64::from(query.limit) + 1)
    .fetch_all(&mut *tx)
    .await?;
    let mut entries = Vec::with_capacity(rows.len());
    for row in &rows {
        entries.push(FailureHistoryEntry {
            record: decode_negative_cache(row)?,
            current_version: row.try_get("current_version")?,
        });
    }
    let failures = current_failures(&mut tx, &query.task_id, now).await?;
    tx.commit().await?;
    Ok(FailureHistoryPage { entries, failures })
}
