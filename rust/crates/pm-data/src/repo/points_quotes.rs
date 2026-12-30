use super::PgRepositories;
use crate::DataError;
use serde_json::{json, Value};
use sqlx::Row;

impl PgRepositories {
    /// Look up trusted reward features consistently across every presentation of a node.
    pub async fn point_quote_targets(
        &self,
        keys: &[(String, String)],
        now: f64,
        lease_confirmed: bool,
    ) -> Result<Vec<Value>, DataError> {
        let (tasks, nodes): (Vec<&str>, Vec<&str>) = keys
            .iter()
            .map(|(task, node)| (task.as_str(), node.as_str()))
            .unzip();
        let rows = sqlx::query(
            r#"
            WITH RECURSIVE requested AS (
                SELECT DISTINCT task_id, node_id
                FROM unnest($1::text[], $2::text[]) AS r(task_id, node_id)
            ),
            task_scope AS MATERIALIZED (
                SELECT n.task_id, n.node_id, n.parent_node_id, n.depends_on
                FROM nodes n
                WHERE n.task_id IN (SELECT task_id FROM requested)
                    AND n.status NOT IN ('VERIFIED', 'PRUNED')
            ),
            links AS MATERIALIZED (
                SELECT s.task_id, s.node_id AS dependent, d.prerequisite
                FROM task_scope s
                CROSS JOIN LATERAL jsonb_array_elements_text(s.depends_on::jsonb) d(prerequisite)
                UNION ALL
                SELECT s.task_id, s.parent_node_id, s.node_id
                FROM task_scope s
                JOIN task_scope parent ON parent.task_id = s.task_id
                    AND parent.node_id = s.parent_node_id
                UNION ALL
                SELECT e.task_id, e.parent_id, e.child_id
                FROM node_edges e
                JOIN task_scope parent ON parent.task_id = e.task_id AND parent.node_id = e.parent_id
            )
            SELECT n.task_id, n.node_id, n.difficulty,
                GREATEST(0::float8, ($3 - COALESCE(n.points_created_at, f.oldest, $3)) / 3600::float8)
                    AS stalled_hours,
                f.failures AS failed_attempts, d.blocked AS blocked_descendants,
                parent.contributor AS parent_author
            FROM requested r
            JOIN LATERAL (
                SELECT r.node_id WHERE r.node_id <> ''
                UNION ALL
                (
                    SELECT candidate.node_id
                    FROM nodes candidate
                    WHERE r.node_id = '' AND candidate.task_id = r.task_id
                        AND candidate.parent_node_id IS NULL AND candidate.status <> 'PRUNED'
                    ORDER BY candidate.seq, candidate.node_id
                    LIMIT 1
                )
            ) target ON TRUE
            JOIN nodes n ON n.task_id = r.task_id AND n.node_id = target.node_id
            JOIN tasks t ON t.task_id = n.task_id
            LEFT JOIN nodes parent ON parent.node_id = n.parent_node_id
            CROSS JOIN LATERAL (
                SELECT LEAST(32, count(DISTINCT j.member_id)) AS failures,
                       min(created_at) AS oldest
                FROM external_verification_jobs j
                WHERE j.node_id = n.node_id AND j.node_version = n.version
                    AND j.operation = 'submit_proof' AND NOT j.pending
                    AND j.created_at >= $3 - (30 * 24 * 60 * 60)
                    AND j.result_json::jsonb->>'execution_class' IN ('PROOF_REJECTED', 'LEAN_DIAG')
            ) f
            CROSS JOIN LATERAL (
                WITH RECURSIVE downstream(node_id) AS (
                    SELECT dependent FROM links
                    WHERE task_id = n.task_id AND prerequisite = n.node_id
                    UNION
                    SELECT links.dependent FROM links JOIN downstream
                        ON links.prerequisite = downstream.node_id
                    WHERE links.task_id = n.task_id
                )
                SELECT count(*) AS blocked FROM downstream WHERE node_id <> n.node_id
            ) d
            WHERE t.status = 'ACTIVE' AND (
                ($4 AND n.status = 'LEASED' AND n.lease_expires_at > $3)
                OR (NOT $4 AND t.dispatch_enabled = 1 AND n.dispatch_paused = 0
                    AND (n.status = 'OPEN' OR (n.status = 'LEASED' AND n.lease_expires_at <= $3))
                    AND NOT EXISTS (
                        SELECT 1 FROM nodes child
                        WHERE child.task_id = n.task_id AND child.parent_node_id = n.node_id
                            AND child.status <> 'PRUNED'
                    )
                    AND NOT EXISTS (
                        SELECT 1 FROM node_edges e JOIN nodes child ON child.node_id = e.child_id
                        WHERE e.task_id = n.task_id AND e.parent_id = n.node_id
                            AND child.status <> 'PRUNED'
                    )))
            "#,
        )
        .bind(tasks)
        .bind(nodes)
        .bind(now)
        .bind(lease_confirmed)
        .fetch_all(self.pool.pool())
        .await?;
        rows.iter()
            .map(|row| {
                let task_id: &str = row.try_get("task_id")?;
                let node_id: &str = row.try_get("node_id")?;
                Ok(json!({
                    "target_type": "proof_node",
                    "target_key": pm_domain::points_proof_target_key(task_id, node_id),
                    "task_id": task_id,
                    "node_id": node_id,
                    "difficulty": row.try_get::<&str, _>("difficulty")?,
                    "stalled_hours": row.try_get::<f64, _>("stalled_hours")?,
                    "failed_attempts": row.try_get::<i64, _>("failed_attempts")?,
                    "blocked_descendants": row.try_get::<i64, _>("blocked_descendants")?,
                    "parent_author": row.try_get::<Option<&str>, _>("parent_author")?,
                    "lease_confirmed": lease_confirmed,
                }))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    fn effective_failed_attempts(member_ids: &[&str]) -> i64 {
        BTreeSet::from_iter(member_ids.iter().copied())
            .len()
            .min(32) as i64
    }

    #[test]
    fn repeated_failures_by_one_member_do_not_farm_quote_features() {
        assert_eq!(
            effective_failed_attempts(&["member-a", "member-a", "member-a"]),
            1
        );
        assert_eq!(
            effective_failed_attempts(&["member-a", "member-b", "member-c"]),
            3
        );
        assert_eq!(effective_failed_attempts(&["member-a"; 40]), 1);
    }
}
