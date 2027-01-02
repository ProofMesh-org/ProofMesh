use super::PgRepositories;
use crate::DataError;
use serde_json::{json, Value};
use sqlx::{postgres::PgRow, Postgres, Row, Transaction};
use std::collections::{BTreeSet, HashMap, HashSet};

/// Trusted reward-feature payload for one confirmed active lease paired with
/// PostgreSQL's canonical `btrim(nodes.lease_member_key)`.
#[derive(Debug, Clone, PartialEq)]
pub struct PointConfirmedLeaseQuoteTarget {
    pub member_id: String,
    pub target: Value,
}

/// Confirmed lease quote locking is strictly bounded to freshly started
/// leases (<< 3h quote TTL) so stale polls or replays after `renew_lease`
/// can never mint a fresh locked quote or farm `stalled_hours` / nighttime theta.
const CONFIRMED_LEASE_QUOTE_FRESHNESS_SECS: f64 = 120.0;

fn count_blocked_descendants(
    adjacency: Option<&HashMap<&str, Vec<&str>>>,
    start_node: &str,
) -> i64 {
    let Some(edges_by_prereq) = adjacency else {
        return 0;
    };
    let Some(first_hop) = edges_by_prereq.get(start_node) else {
        return 0;
    };
    let mut visited: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = Vec::with_capacity(first_hop.len());
    for &dep in first_hop {
        if visited.insert(dep) {
            stack.push(dep);
        }
    }
    while let Some(curr) = stack.pop() {
        if let Some(next_hops) = edges_by_prereq.get(curr) {
            for &dep in next_hops {
                if visited.insert(dep) {
                    stack.push(dep);
                }
            }
        }
    }
    visited.remove(start_node);
    visited.len() as i64
}

async fn load_blocked_descendant_links(
    tx: &mut Transaction<'_, Postgres>,
    active_task_ids: &[&str],
) -> Result<Vec<PgRow>, DataError> {
    let rows = sqlx::query(
        r#"
        WITH task_scope AS MATERIALIZED (
            SELECT n.task_id, n.node_id, n.parent_node_id, n.depends_on
            FROM nodes n
            WHERE n.task_id = ANY($1::text[])
                AND n.status NOT IN ('VERIFIED', 'PRUNED')
        )
        SELECT s.task_id, s.node_id AS dependent, d.prerequisite
        FROM task_scope s
        CROSS JOIN LATERAL jsonb_array_elements_text(s.depends_on::jsonb) d(prerequisite)
        WHERE s.depends_on <> '[]'
        UNION ALL
        SELECT s.task_id, s.parent_node_id, s.node_id
        FROM task_scope s
        JOIN task_scope parent ON parent.task_id = s.task_id
            AND parent.node_id = s.parent_node_id
        UNION ALL
        SELECT e.task_id, e.parent_id, e.child_id
        FROM node_edges e
        JOIN task_scope parent ON parent.task_id = e.task_id AND parent.node_id = e.parent_id
        "#,
    )
    .bind(active_task_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows)
}

fn build_task_adjacency<'a>(
    link_rows: &'a [PgRow],
) -> Result<HashMap<&'a str, HashMap<&'a str, Vec<&'a str>>>, DataError> {
    let mut graph: HashMap<&'a str, HashMap<&'a str, Vec<&'a str>>> = HashMap::new();
    for row in link_rows {
        let task_id: &str = row.try_get("task_id")?;
        let dependent: &str = row.try_get("dependent")?;
        let prerequisite: &str = row.try_get("prerequisite")?;
        graph
            .entry(task_id)
            .or_default()
            .entry(prerequisite)
            .or_default()
            .push(dependent);
    }
    Ok(graph)
}

fn build_proof_quote_target(
    row: &PgRow,
    graph: &HashMap<&str, HashMap<&str, Vec<&str>>>,
    lease_confirmed: bool,
) -> Result<Value, DataError> {
    let task_id: &str = row.try_get("task_id")?;
    let node_id: &str = row.try_get("node_id")?;
    let blocked_descendants = count_blocked_descendants(graph.get(task_id), node_id);
    Ok(json!({
        "target_type": "proof_node",
        "target_key": pm_domain::points_proof_target_key(task_id, node_id),
        "task_id": task_id,
        "node_id": node_id,
        "difficulty": row.try_get::<&str, _>("difficulty")?,
        "stalled_hours": row.try_get::<f64, _>("stalled_hours")?,
        "failed_attempts": row.try_get::<i64, _>("failed_attempts")?,
        "blocked_descendants": blocked_descendants,
        "parent_author": row.try_get::<Option<&str>, _>("parent_author")?,
        "lease_confirmed": lease_confirmed,
    }))
}

impl PgRepositories {
    /// Look up trusted browse-only reward features consistently across open/claimable nodes.
    /// Confirmed lease locking MUST use [`Self::point_confirmed_lease_quote_target`].
    pub async fn point_quote_targets(
        &self,
        keys: &[(String, String)],
        now: f64,
    ) -> Result<Vec<Value>, DataError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let (tasks, nodes): (Vec<&str>, Vec<&str>) = keys
            .iter()
            .map(|(task, node)| (task.as_str(), node.as_str()))
            .unzip();
        let mut tx = self.pool.begin_read_only().await?;
        let rows = sqlx::query(
            r#"
            WITH requested AS (
                SELECT DISTINCT task_id, node_id
                FROM unnest($1::text[], $2::text[]) AS r(task_id, node_id)
            )
            SELECT n.task_id, n.node_id, n.difficulty,
                GREATEST(0::float8, ($3 - COALESCE(n.points_created_at, f.oldest, $3)) / 3600::float8)
                    AS stalled_hours,
                f.failures AS failed_attempts,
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
            WHERE t.status = 'ACTIVE'
              AND t.dispatch_enabled = 1
              AND n.dispatch_paused = 0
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
              )
            "#,
        )
        .bind(tasks)
        .bind(nodes)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;

        if rows.is_empty() {
            tx.commit().await?;
            return Ok(Vec::new());
        }

        let mut matched_tasks = BTreeSet::new();
        for row in &rows {
            matched_tasks.insert(row.try_get::<&str, _>("task_id")?);
        }
        let active_task_ids: Vec<&str> = matched_tasks.into_iter().collect();
        let link_rows = load_blocked_descendant_links(&mut tx, &active_task_ids).await?;
        tx.commit().await?;

        let graph = build_task_adjacency(&link_rows)?;
        rows.iter()
            .map(|row| build_proof_quote_target(row, &graph, false))
            .collect()
    }

    /// Look up trusted reward features for a single freshly started, confirmed
    /// active lease owned by `member_id` at the exact `lease_epoch`.
    pub async fn point_confirmed_lease_quote_target(
        &self,
        task_id: &str,
        node_id: &str,
        lease_epoch: i32,
        member_id: &str,
        now: f64,
    ) -> Result<Option<PointConfirmedLeaseQuoteTarget>, DataError> {
        if task_id.trim().is_empty() || node_id.trim().is_empty() || member_id.trim().is_empty() {
            return Ok(None);
        }
        let mut tx = self.pool.begin_read_only().await?;
        let checked_at = crate::lease_clock::lease_now(&mut tx, now).await?;
        let row = sqlx::query(
            r#"
            SELECT n.task_id, n.node_id, n.difficulty,
                btrim(n.lease_member_key) AS lease_member_key,
                GREATEST(0::float8, ($5 - COALESCE(n.points_created_at, f.oldest, $5)) / 3600::float8)
                    AS stalled_hours,
                f.failures AS failed_attempts,
                parent.contributor AS parent_author
            FROM nodes n
            JOIN tasks t ON t.task_id = n.task_id
            LEFT JOIN nodes parent ON parent.node_id = n.parent_node_id
            CROSS JOIN LATERAL (
                SELECT LEAST(32, count(DISTINCT j.member_id)) AS failures,
                       min(created_at) AS oldest
                FROM external_verification_jobs j
                WHERE j.node_id = n.node_id AND j.node_version = n.version
                    AND j.operation = 'submit_proof' AND NOT j.pending
                    AND j.created_at >= $5 - (30 * 24 * 60 * 60)
                    AND j.result_json::jsonb->>'execution_class' IN ('PROOF_REJECTED', 'LEAN_DIAG')
            ) f
            WHERE n.task_id = $1
              AND n.node_id = $2
              AND t.status = 'ACTIVE'
              AND n.status = 'LEASED'
              AND n.lease_expires_at > $5
              AND n.lease_epoch = $3
              AND lower(btrim(n.lease_member_key)) = lower(btrim($4))
              AND EXISTS (
                  SELECT 1 FROM contribution_sessions cs
                  WHERE cs.node_id = n.node_id
                    AND cs.task_id = n.task_id
                    AND cs.lease_epoch = n.lease_epoch
                    AND lower(btrim(cs.member_key)) = lower(btrim($4))
                    AND cs.outcome = 'ACTIVE'
                    AND cs.started_at >= $5 - $6
                    AND cs.started_at <= $5
              )
            "#,
        )
        .bind(task_id)
        .bind(node_id)
        .bind(lease_epoch)
        .bind(member_id)
        .bind(checked_at)
        .bind(CONFIRMED_LEASE_QUOTE_FRESHNESS_SECS)
        .fetch_optional(&mut *tx)
        .await?;

        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };

        let link_rows = load_blocked_descendant_links(&mut tx, &[task_id]).await?;
        tx.commit().await?;

        let graph = build_task_adjacency(&link_rows)?;
        let canonical_member_id: String = row.try_get("lease_member_key")?;
        let target = build_proof_quote_target(&row, &graph, true)?;
        Ok(Some(PointConfirmedLeaseQuoteTarget {
            member_id: canonical_member_id,
            target,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::count_blocked_descendants;
    use std::collections::HashMap;

    #[test]
    fn blocked_descendants_deduplicates_diamonds_and_excludes_self_cycles() {
        let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
        adj.insert("leaf", vec!["mid_a", "mid_b", "leaf"]);
        adj.insert("mid_a", vec!["root"]);
        adj.insert("mid_b", vec!["root", "shared_parent"]);
        adj.insert("root", vec!["leaf"]);

        assert_eq!(count_blocked_descendants(Some(&adj), "leaf"), 4);
        assert_eq!(count_blocked_descendants(Some(&adj), "mid_a"), 4);
        assert_eq!(count_blocked_descendants(Some(&adj), "shared_parent"), 0);
        assert_eq!(count_blocked_descendants(None, "leaf"), 0);
    }
}
