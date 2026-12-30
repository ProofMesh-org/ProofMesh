//! Bounded workbench reads. Keep keys and counts separate from node previews so
//! even a wide task never materializes proof bodies in the Host.
use super::{rows, DataError, PgConnection, PgRepositories, TaskSummaryRecord, TreePageQuery};
use pm_domain::NodeSummaryRecord;
use serde::{Deserialize, Serialize};
use sqlx::{postgres::PgRow, Row};
use std::collections::BTreeMap;

#[derive(Debug)]
pub struct TreeNode {
    pub node: NodeSummaryRecord,
    pub has_children: bool,
    pub is_shared: bool,
    pub has_failure_history: Option<bool>,
    pub ancestors: Option<(Vec<String>, bool)>,
}

impl TreeNode {
    fn decode(row: &PgRow, search: bool) -> Result<Self, DataError> {
        Ok(Self {
            node: rows::node_preview(row)?,
            has_children: row.try_get("has_children")?,
            is_shared: row.try_get("is_shared")?,
            has_failure_history: row.try_get("has_failure_history")?,
            ancestors: if search {
                Some((
                    row.try_get("ancestor_ids")?,
                    row.try_get("ancestors_truncated")?,
                ))
            } else {
                None
            },
        })
    }
}

#[derive(Debug)]
pub struct TreeContext {
    pub imports: Vec<String>,
    pub frozen_statement: String,
    pub shared_prelude: String,
}

#[derive(Debug)]
pub struct TreeOverview {
    pub task: TaskSummaryRecord,
    pub merge_mode: String,
    pub counts: BTreeMap<&'static str, i64>,
    pub pruned_nodes_count: i64,
    pub root: Option<TreeNode>,
    pub context: Option<TreeContext>,
}

/// The exclusive key and the graph state that gave rise to it. The service
/// binds it to the caller's task, branch/search and visibility before use.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TreeCursor {
    pub revision: i64,
    pub seq: i64,
    pub node_id: String,
    pub version: i32,
}

// This repeats the catalogue's definition of a leaf: shared children also
// disqualify a parent. Count a shared node only once and use current-version
// failures only, with a bounded lookup in cache_lookup.
const OVERVIEW: &str = "
WITH scoped AS MATERIALIZED (
    SELECT node_id, parent_node_id, version, dispatch_paused,
        CASE WHEN status = 'LEASED' AND lease_expires_at <= $2 THEN 'OPEN' ELSE status END AS status
    FROM nodes WHERE task_id = $1
), parents AS (
    SELECT parent_node_id FROM scoped WHERE parent_node_id IS NOT NULL AND status <> 'PRUNED'
    UNION
    SELECT e.parent_id FROM node_edges e JOIN scoped c ON c.node_id = e.child_id
    WHERE e.task_id = $1 AND c.status <> 'PRUNED'
), totals AS (
    SELECT count(*) FILTER (WHERE n.status <> 'PRUNED') AS all_count,
        count(*) FILTER (WHERE n.status = 'PRUNED') AS pruned_nodes_count,
        count(*) FILTER (WHERE n.status='OPEN') AS open_count,
        count(*) FILTER (WHERE n.status='LEASED') AS leased_nodes,
        count(*) FILTER (WHERE n.status='VERIFYING') AS verifying_count,
        count(*) FILTER (WHERE n.status='VERIFIED') AS verified_count,
        count(*) FILTER (WHERE n.status='DECOMPOSED') AS decomposed_count,
        count(*) FILTER (WHERE n.status='NEEDS_REPLAN') AS needs_replan_nodes,
        count(*) FILTER (WHERE n.dispatch_paused=1 AND n.status <> 'PRUNED') AS paused_all,
        count(*) FILTER (WHERE n.dispatch_paused=1 AND n.status IN ('OPEN','LEASED','NEEDS_REPLAN')) AS paused_count,
        count(*) FILTER (WHERE p.parent_node_id IS NULL AND n.status <> 'PRUNED') AS total_leaves,
        count(*) FILTER (WHERE p.parent_node_id IS NULL AND n.status='VERIFIED') AS verified_leaves,
        count(*) FILTER (WHERE p.parent_node_id IS NULL AND n.status='OPEN' AND n.dispatch_paused=0) AS open_leaves,
        count(*) FILTER (WHERE $3 AND n.status <> 'PRUNED' AND (
            SELECT TRUE FROM negative_cache c
            WHERE c.node_id=n.node_id AND c.version=n.version LIMIT 1
        )) AS failed_count
    FROM scoped n LEFT JOIN parents p ON p.parent_node_id=n.node_id
)
SELECT t.task_id, t.module_name, t.status, t.backend, t.owner_planner, t.co_planners,
    t.priority, t.tags, t.dispatch_enabled, t.pause_reason, t.merge_mode,
    CASE WHEN t.status='ACTIVE' AND t.dispatch_enabled=1 THEN open_leaves ELSE 0 END AS open_nodes,
    totals.*
FROM tasks t CROSS JOIN totals WHERE t.task_id=$1";

// $1 = task, $2 = time, $3 = visible failure history. Apply these columns
// only to the bounded page. The full statement and depends_on live on /nodes/:id.
// Order the shared-child probe by the last key of (task_id, parent_id, child_id).
// With most edges on one parent, an unordered LIMIT may scan node_edges per row.
const NODE_FIELDS: &str = "
    n.node_id, n.task_id, n.seq, n.version,
    (SELECT p.node_id FROM nodes p WHERE p.task_id=$1 AND p.node_id=n.parent_node_id
        AND p.status <> 'PRUNED') AS parent_node_id,
    left(n.statement, 240) AS statement,
    CASE WHEN n.status='LEASED' AND n.lease_expires_at <= $2 THEN 'OPEN' ELSE n.status END AS status,
    n.dispatch_paused, n.difficulty, n.min_tier, n.preferred_tier, n.claimed_by,
    n.lease_epoch, n.lease_expires_at, n.model_id, n.model_family, n.harness,
    CASE WHEN $3 THEN COALESCE((
        SELECT TRUE FROM negative_cache c
        WHERE c.node_id=n.node_id AND c.version=n.version LIMIT 1
    ), FALSE) END AS has_failure_history,
    COALESCE((
        SELECT TRUE FROM nodes c
        WHERE c.task_id=$1 AND c.parent_node_id=n.node_id AND c.status <> 'PRUNED' LIMIT 1
    ), FALSE) OR COALESCE((
        SELECT TRUE FROM node_edges e JOIN nodes c ON c.task_id=e.task_id AND c.node_id=e.child_id
        WHERE e.task_id=$1 AND e.parent_id=n.node_id AND c.status <> 'PRUNED'
        ORDER BY e.child_id LIMIT 1
    ), FALSE) AS has_children";

pub(super) async fn overview(
    repo: &PgRepositories,
    task_id: &str,
    now: f64,
    history: bool,
    context: bool,
) -> Result<TreeOverview, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let row = sqlx::query(OVERVIEW)
        .bind(task_id)
        .bind(now)
        .bind(history)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| DataError::NotFound(task_id.into()))?;
    let root = sqlx::query(&format!(
        "SELECT {NODE_FIELDS}, FALSE AS is_shared FROM nodes n
         WHERE n.task_id=$1 AND n.parent_node_id IS NULL AND n.status <> 'PRUNED'
         ORDER BY n.seq, n.node_id LIMIT 1"
    ))
    .bind(task_id)
    .bind(now)
    .bind(history)
    .fetch_optional(&mut *tx)
    .await?;
    let context = if context {
        let ctx = sqlx::query(
            "SELECT imports, frozen_statement, shared_prelude FROM tasks WHERE task_id=$1",
        )
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await?;
        Some(TreeContext {
            imports: rows::strings(&ctx, "imports")?,
            frozen_statement: ctx.try_get("frozen_statement")?,
            shared_prelude: ctx.try_get("shared_prelude")?,
        })
    } else {
        None
    };
    tx.commit().await?;
    let mut counts = BTreeMap::from([
        ("ALL", row.try_get("all_count")?),
        ("OPEN", row.try_get("open_count")?),
        ("LEASED", row.try_get("leased_nodes")?),
        ("VERIFYING", row.try_get("verifying_count")?),
        ("VERIFIED", row.try_get("verified_count")?),
        ("DECOMPOSED", row.try_get("decomposed_count")?),
        ("NEEDS_REPLAN", row.try_get("needs_replan_nodes")?),
        ("PAUSED", row.try_get("paused_all")?),
    ]);
    if history {
        counts.insert("FAILED_HISTORY", row.try_get("failed_count")?);
    }
    Ok(TreeOverview {
        task: TaskSummaryRecord {
            task_id: row.try_get("task_id")?,
            module_name: row.try_get("module_name")?,
            status: row.try_get("status")?,
            backend: row.try_get("backend")?,
            owner_planner: row.try_get("owner_planner")?,
            co_planners: rows::strings(&row, "co_planners")?,
            priority: row.try_get("priority")?,
            tags: rows::strings(&row, "tags")?,
            dispatch_enabled: row.try_get::<i32, _>("dispatch_enabled")? != 0,
            pause_reason: row.try_get("pause_reason")?,
            open_nodes: row.try_get("open_nodes")?,
            leased_nodes: counts["LEASED"],
            verified_leaves: row.try_get("verified_leaves")?,
            total_leaves: row.try_get("total_leaves")?,
            needs_replan_nodes: counts["NEEDS_REPLAN"],
            paused_count: row.try_get("paused_count")?,
            ..Default::default()
        },
        merge_mode: row.try_get("merge_mode")?,
        pruned_nodes_count: row.try_get("pruned_nodes_count")?,
        counts,
        root: root
            .as_ref()
            .map(|r| TreeNode::decode(r, false))
            .transpose()?,
        context,
    })
}

// The inner scans and the final merge all stop at limit+1. Exclude secondary
// edges to the same primary child so UNION ALL never repeats a sibling.
const BRANCH: &str = "
WITH page AS MATERIALIZED (
    (SELECT seq, node_id, FALSE AS is_shared FROM nodes
     WHERE task_id=$1 AND parent_node_id=$4 AND status <> 'PRUNED'
       AND (seq, node_id) > ($5, $6)
     ORDER BY seq, node_id LIMIT $7)
    UNION ALL
    (SELECT n.seq, n.node_id, TRUE AS is_shared FROM node_edges e
     JOIN nodes n ON n.task_id=e.task_id AND n.node_id=e.child_id
     WHERE e.task_id=$1 AND e.parent_id=$4 AND n.status <> 'PRUNED'
       AND n.parent_node_id IS DISTINCT FROM $4 AND (n.seq, n.node_id) > ($5, $6)
     ORDER BY n.seq, n.node_id LIMIT $7)
    ORDER BY seq, node_id LIMIT $7
)";

// Reuse the exact same literal search and effective lease status for cursor
// validation. Never match the stale owner of an expired lease.
const SEARCH_MATCH: &str = "
    CASE $4::text
        WHEN 'ALL' THEN TRUE
        WHEN 'PAUSED' THEN n.dispatch_paused=1
        WHEN 'FAILED_HISTORY' THEN (SELECT TRUE FROM negative_cache c
            WHERE c.node_id=n.node_id AND c.version=n.version LIMIT 1)
        ELSE (CASE WHEN n.status='LEASED' AND n.lease_expires_at <= $2
                   THEN 'OPEN' ELSE n.status END) = $4
    END
    AND ($5::text = '' OR strpos(lower(concat_ws(' ', n.node_id,
        CASE WHEN n.status='LEASED' AND n.lease_expires_at <= $2 THEN 'OPEN' ELSE n.status END,
        n.statement, CASE WHEN n.status='LEASED' AND (n.lease_expires_at > $2 OR n.lease_expires_at IS NULL)
                          THEN n.claimed_by END,
        n.contributor, n.planner_guidance, n.pause_reason, n.pause_category)), lower($5)) > 0)";

// The recursion starts at page keys only. A path returns one extra parent as
// a continuation. Search returns eight ancestor IDs and one truncation bit.
fn lineage(depth: &str) -> String {
    format!("walk AS (
        SELECT n.node_id AS origin, n.node_id, n.parent_node_id, 0 AS depth, ARRAY[n.node_id] AS seen
        FROM page k JOIN nodes n ON n.node_id=k.node_id AND n.task_id=$1
        UNION ALL
        SELECT w.origin, p.node_id, p.parent_node_id, w.depth+1, w.seen || p.node_id
        FROM walk w JOIN nodes p ON p.node_id=w.parent_node_id
        WHERE p.task_id=$1 AND p.status <> 'PRUNED'
            AND w.depth < {depth} AND NOT (p.node_id = ANY(w.seen))
    )")
}

fn search_sql() -> String {
    let walk = lineage("9");
    format!("WITH RECURSIVE page AS MATERIALIZED (
        SELECT n.seq, n.node_id FROM nodes n
        WHERE n.task_id=$1 AND n.status <> 'PRUNED'
          AND (n.seq, n.node_id) > ($6, $7) AND {SEARCH_MATCH}
        ORDER BY n.seq, n.node_id LIMIT $8
    ), {walk}, paths AS (
        SELECT origin,
            COALESCE(array_agg(node_id ORDER BY depth DESC) FILTER (WHERE depth BETWEEN 1 AND 8), '{{}}') AS ancestor_ids,
            max(depth)>8 AS ancestors_truncated
        FROM walk GROUP BY origin
    )
    SELECT {NODE_FIELDS}, FALSE AS is_shared, paths.ancestor_ids, paths.ancestors_truncated
    FROM page k JOIN nodes n ON n.node_id=k.node_id AND n.task_id=$1
    JOIN paths ON paths.origin=k.node_id
    ORDER BY k.seq, k.node_id")
}

async fn check_anchor(
    db: &mut PgConnection,
    task_id: &str,
    now: f64,
    query: &TreePageQuery,
    cursor: &TreeCursor,
    revision: i64,
) -> Result<(), DataError> {
    let valid = revision == cursor.revision && sqlx::query(&format!(
        "SELECT 1 FROM nodes n
         WHERE n.task_id=$1 AND n.status <> 'PRUNED'
           AND n.seq=$6 AND n.node_id=$7 AND n.version=$8
           AND ($3::text IS NULL OR n.parent_node_id=$3 OR EXISTS (
                SELECT 1 FROM node_edges e WHERE e.task_id=$1 AND e.parent_id=$3 AND e.child_id=n.node_id
           ))
           AND {SEARCH_MATCH}"
    )).bind(task_id).bind(now).bind(&query.parent_node_id).bind(&query.status)
        .bind(&query.q).bind(cursor.seq).bind(&cursor.node_id).bind(cursor.version)
        .fetch_optional(db).await?.is_some();
    if !valid {
        return Err(DataError::Conflict("stale tree cursor".into()));
    }
    Ok(())
}

pub(super) async fn page(
    repo: &PgRepositories,
    task_id: &str,
    now: f64,
    history: bool,
    query: &TreePageQuery,
    cursor: Option<&TreeCursor>,
) -> Result<(Vec<TreeNode>, Option<TreeCursor>), DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    // A subtree replan bumps the target version. Scope invalidation to that
    // branch. Searches span the task and also notice replans outside the page.
    let revision = if let Some(parent) = &query.parent_node_id {
        sqlx::query_scalar::<_, i64>(
            "SELECT version::bigint FROM nodes WHERE task_id=$1 AND node_id=$2 AND status <> 'PRUNED'"
        ).bind(task_id).bind(parent).fetch_optional(&mut *tx).await?
            .ok_or_else(|| DataError::NotFound(parent.clone()))?
    } else {
        sqlx::query_scalar::<_, i64>(
            "SELECT (SELECT COALESCE(sum(replan_count),0) FROM nodes WHERE task_id=$1 AND replan_count>0)
             FROM tasks WHERE task_id=$1"
        ).bind(task_id).fetch_optional(&mut *tx).await?
            .ok_or_else(|| DataError::NotFound(task_id.into()))?
    };
    if let Some(anchor) = cursor {
        check_anchor(&mut tx, task_id, now, query, anchor, revision).await?;
    }
    let (seq, id) = cursor.map_or((i64::MIN, ""), |c| (c.seq, c.node_id.as_str()));
    let rows = if let Some(parent) = &query.parent_node_id {
        sqlx::query(&format!(
            "{BRANCH}
             SELECT {NODE_FIELDS}, k.is_shared FROM page k
             JOIN nodes n ON n.task_id=$1 AND n.node_id=k.node_id
             ORDER BY k.seq, k.node_id"
        ))
        .bind(task_id)
        .bind(now)
        .bind(history)
        .bind(parent)
        .bind(seq)
        .bind(id)
        .bind(query.limit + 1)
        .fetch_all(&mut *tx)
        .await?
    } else {
        sqlx::query(&search_sql())
            .bind(task_id)
            .bind(now)
            .bind(history)
            .bind(&query.status)
            .bind(&query.q)
            .bind(seq)
            .bind(id)
            .bind(query.limit + 1)
            .fetch_all(&mut *tx)
            .await?
    };
    tx.commit().await?;
    let items = rows
        .iter()
        .take(query.limit as usize)
        .map(|row| TreeNode::decode(row, query.parent_node_id.is_none()))
        .collect::<Result<Vec<_>, _>>()?;
    let next = items
        .last()
        .filter(|_| rows.len() > items.len())
        .map(|item| TreeCursor {
            revision,
            seq: item.node.seq,
            node_id: item.node.node_id.clone(),
            version: item.node.version,
        });
    Ok((items, next))
}

pub(super) async fn path(
    repo: &PgRepositories,
    task_id: &str,
    now: f64,
    history: bool,
    node_id: &str,
    limit: i64,
) -> Result<(Vec<TreeNode>, Option<String>), DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let walk = lineage("$5");
    let rows = sqlx::query(&format!(
        "WITH RECURSIVE page AS (
             SELECT node_id FROM nodes WHERE task_id=$1 AND node_id=$4 AND status <> 'PRUNED'
         ), {walk}
         SELECT {NODE_FIELDS}, FALSE AS is_shared
         FROM walk w JOIN nodes n ON n.node_id=w.node_id AND n.task_id=$1
         ORDER BY w.depth"
    ))
    .bind(task_id)
    .bind(now)
    .bind(history)
    .bind(node_id)
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    if rows.is_empty() {
        return Err(DataError::NotFound(node_id.into()));
    }
    let next = rows
        .get(limit as usize)
        .map(|r| r.try_get("node_id"))
        .transpose()?;
    let items = rows
        .iter()
        .take(limit as usize)
        .map(|row| TreeNode::decode(row, false))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((items, next))
}
