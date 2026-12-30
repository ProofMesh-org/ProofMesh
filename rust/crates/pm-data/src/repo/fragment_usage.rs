//! One snapshot and one row per physical node, independent of DAG fan-in.
//! Measure UTF-8 bytes in PostgreSQL without fetching proof text.
use crate::DataError;
use pm_domain::{ChildNodeSpec, ReplanBudget};
use sqlx::PgConnection;

pub(super) struct FragmentUsage {
    pub current: u64,
    pub merge_mode: String,
    excluded: u64,
    statement: u64,
}

pub(super) async fn fragment_usage(
    db: &mut PgConnection,
    task_id: &str,
    target: Option<&str>,
    pruned: &[String],
) -> Result<Option<FragmentUsage>, DataError> {
    let row = sqlx::query_as::<_, (i64, String, i64, i32)>(
        "SELECT octet_length(t.frozen_statement)::bigint + octet_length(t.shared_prelude)
                   + COALESCE(SUM(n.bytes), 0)::bigint,
                t.merge_mode,
                COALESCE(SUM(n.bytes) FILTER (WHERE n.node_id=$2 OR n.node_id=ANY($3)), 0)::bigint,
                COALESCE(MAX(n.statement_bytes) FILTER (WHERE n.node_id=$2), 0)
         FROM tasks t LEFT JOIN (
             SELECT task_id, node_id, octet_length(statement) AS statement_bytes,
                    octet_length(statement)::bigint +
                    CASE status
                        WHEN 'VERIFIED' THEN COALESCE(octet_length(verified_body),0)::bigint
                                             + COALESCE(octet_length(verified_helpers),0)
                        WHEN 'DECOMPOSED' THEN COALESCE(octet_length(glue_proof),0)::bigint
                                             + COALESCE(octet_length(glue_helpers),0)
                    END AS bytes
             FROM nodes WHERE task_id=$1 AND (status IN ('VERIFIED','DECOMPOSED') OR node_id=$2)
         ) n ON n.task_id=t.task_id
         WHERE t.task_id=$1 AND t.backend='lean'
         GROUP BY t.task_id",
    )
    .bind(task_id)
    .bind(target)
    .bind(pruned)
    .fetch_optional(db)
    .await?;
    Ok(
        row.map(|(current, merge_mode, excluded, statement)| FragmentUsage {
            current: current as u64,
            merge_mode,
            excluded: excluded as u64,
            statement: statement as u64,
        }),
    )
}

/// A bare reset leaves the target OPEN. A replacement charges the target
/// declaration and all new child declarations, just like capacity_preview.
pub(super) async fn check_replan_budget(
    db: &mut PgConnection,
    task_id: &str,
    target: &str,
    pruned: &[String],
    replacement: Option<(&str, &str, &[ChildNodeSpec])>,
) -> Result<Option<ReplanBudget>, DataError> {
    let Some(usage) = fragment_usage(db, task_id, Some(target), pruned).await? else {
        return Ok(None); // Non-Lean tasks have no single-file merge.
    };
    let added = replacement.map_or(0, |(proof, helpers, children)| {
        usage.statement
            + proof.len() as u64
            + helpers.len() as u64
            + children
                .iter()
                .map(|c| c.statement.len() as u64)
                .sum::<u64>()
    });
    let budget = ReplanBudget {
        current_bytes: usage.current,
        projected_bytes: usage.current - usage.excluded + added,
    };
    if !budget.allowed_for_mode(&usage.merge_mode) {
        return Err(DataError::Conflict(budget.rejection()));
    }
    Ok(Some(budget))
}
