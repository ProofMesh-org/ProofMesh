use super::decode_json_vec;
use super::failures::{current_failures, decode_negative_cache};
use crate::{repo::rows::DecodeRow, DataError, PgRepositories};
use pm_domain::*;
use sqlx::Row;

pub(in crate::repo::nodes) async fn get_task_overview_bundle(
    repo: &PgRepositories,
    task_id: &str,
    now: f64,
) -> Result<Option<TaskOverviewBundle>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let task_row = sqlx::query(crate::repo::tasks::TASK)
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(task_row) = task_row else {
        return Ok(None);
    };
    let task = TaskRecord::decode(&task_row)?;

    // Legacy `exploration_*` tables were dropped in migration 0038 (DEC-22 Option A).
    let exploration = None;

    let node_rows = sqlx::query(
        "SELECT node_id, parent_node_id,
                CASE WHEN status = 'LEASED' AND lease_expires_at <= $1 THEN 'OPEN' ELSE status END AS status,
                statement, imports, depends_on, version, replan_count, dispatch_paused,
                pause_reason, pause_category, (glue_proof IS NOT NULL) AS has_glue,
                CASE status
                    WHEN 'VERIFIED' THEN COALESCE(verified_body, '') ~ '[^[:space:]]'
                    WHEN 'DECOMPOSED' THEN COALESCE(glue_proof, '') ~ '[^[:space:]]'
                    ELSE false
                END AS has_assembly_body,
                CASE status
                    WHEN 'VERIFIED' THEN COALESCE(octet_length(verified_body), 0)::bigint
                    WHEN 'DECOMPOSED' THEN COALESCE(octet_length(glue_proof), 0)::bigint
                    ELSE 0
                END AS body_bytes,
                CASE status
                    WHEN 'VERIFIED' THEN COALESCE(octet_length(verified_helpers), 0)::bigint
                    WHEN 'DECOMPOSED' THEN COALESCE(octet_length(glue_helpers), 0)::bigint
                    ELSE 0
                END AS helper_bytes,
                difficulty, min_tier, preferred_tier, claimed_by, lease_expires_at,
                contributor, model_id, model_family, harness, harness_version, planner_guidance,
                hypothesis_changes
         FROM nodes WHERE task_id = $2 ORDER BY seq",
    )
    .bind(now)
    .bind(task_id)
    .fetch_all(&mut *tx)
    .await?;

    let mut nodes = Vec::with_capacity(node_rows.len());
    for row in &node_rows {
        let imports_raw: String = row.try_get("imports")?;
        let depends_raw: String = row.try_get("depends_on")?;
        nodes.push(OverviewNodeRecord {
            node_id: row.try_get("node_id")?,
            parent_node_id: row.try_get("parent_node_id")?,
            status: row.try_get("status")?,
            statement: row.try_get("statement")?,
            imports: decode_json_vec(&imports_raw)?,
            depends_on: decode_json_vec(&depends_raw)?,
            version: row.try_get("version")?,
            replan_count: row.try_get("replan_count")?,
            dispatch_paused: row.try_get::<i32, _>("dispatch_paused")? != 0,
            pause_reason: row.try_get("pause_reason")?,
            pause_category: row.try_get("pause_category")?,
            has_glue: row.try_get("has_glue")?,
            has_assembly_body: row.try_get("has_assembly_body")?,
            assembly_fragment_bytes: row.try_get::<i64, _>("body_bytes")?
                + row.try_get::<i64, _>("helper_bytes")?,
            assembly_helper_bytes: row.try_get("helper_bytes")?,
            difficulty: row.try_get("difficulty")?,
            min_tier: row.try_get("min_tier")?,
            preferred_tier: row.try_get("preferred_tier")?,
            claimed_by: row.try_get("claimed_by")?,
            lease_expires_at: row.try_get("lease_expires_at")?,
            contributor: row.try_get("contributor")?,
            model_id: row.try_get("model_id")?,
            model_family: row.try_get("model_family")?,
            harness: row.try_get("harness")?,
            harness_version: row.try_get("harness_version")?,
            planner_guidance: row.try_get("planner_guidance")?,
            hypothesis_changes: row.try_get("hypothesis_changes")?,
        });
    }

    let edge_rows =
        sqlx::query("SELECT parent_id, child_id FROM node_edges WHERE task_id = $1 ORDER BY seq")
            .bind(task_id)
            .fetch_all(&mut *tx)
            .await?;
    let mut shared_edges = Vec::with_capacity(edge_rows.len());
    for row in &edge_rows {
        shared_edges.push((row.try_get("parent_id")?, row.try_get("child_id")?));
    }

    let note_rows = sqlx::query(
        "SELECT note_id, task_id, node_id, author_member, author_role, kind, authority, content, created_at
         FROM task_notes WHERE task_id = $1 ORDER BY note_id DESC LIMIT 20",
    )
    .bind(task_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut recent_notes = Vec::with_capacity(note_rows.len());
    for row in &note_rows {
        recent_notes.push(TaskNoteRecord {
            note_id: row.try_get("note_id")?,
            task_id: row.try_get("task_id")?,
            node_id: row.try_get("node_id")?,
            author_member: row.try_get("author_member")?,
            author_role: row.try_get("author_role")?,
            kind: row.try_get("kind")?,
            authority: row.try_get("authority")?,
            content: row.try_get("content")?,
            created_at: row.try_get("created_at")?,
        });
    }
    recent_notes.reverse();

    let failure_history = current_failures(&mut tx, task_id, now).await?;

    let agg_rows = sqlx::query(
        "SELECT aggregate_id, node_version, failure_class, prerequisite, status,
                failure_count, streak_count, member_keys, node_ids, paused_node_ids,
                pause_threshold, last_failure_id, created_at, updated_at, resolved_at,
                resolution_reason
         FROM failure_aggregates
         WHERE task_id = $1
         ORDER BY CASE status WHEN 'PAUSED' THEN 0 WHEN 'OPEN' THEN 1 ELSE 2 END, updated_at DESC
         LIMIT 50",
    )
    .bind(task_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut failure_aggregates = Vec::with_capacity(agg_rows.len());
    for row in &agg_rows {
        let member_keys_raw: String = row.try_get("member_keys")?;
        let node_ids_raw: String = row.try_get("node_ids")?;
        let paused_raw: String = row.try_get("paused_node_ids")?;
        failure_aggregates.push(OverviewFailureAggregateRecord {
            aggregate_id: row.try_get("aggregate_id")?,
            node_version: row.try_get("node_version")?,
            failure_class: row.try_get("failure_class")?,
            prerequisite: row.try_get("prerequisite")?,
            status: row.try_get("status")?,
            failure_count: row.try_get("failure_count")?,
            streak_count: row.try_get("streak_count")?,
            member_keys: decode_json_vec(&member_keys_raw)?,
            node_ids: decode_json_vec(&node_ids_raw)?,
            paused_node_ids: decode_json_vec(&paused_raw)?,
            pause_threshold: row.try_get("pause_threshold")?,
            last_failure_id: row.try_get("last_failure_id")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            resolved_at: row.try_get("resolved_at")?,
            resolution_reason: row.try_get("resolution_reason")?,
        });
    }

    let prop_rows = sqlx::query(
        "SELECT proposal_id, task_id, target_node_id, proposer_member, proposer_model_id,
                proposer_model_family, proposer_harness, proposer_tier, status,
                keep_children, shared_child_ids, child_specs, glue_proof, glue_helpers,
                rationale, target_version, reviewed_by, review_note, reviewed_at, created_at, seq
         FROM replan_proposals
         WHERE task_id = $1 AND status = 'PENDING'
         ORDER BY created_at DESC, seq DESC",
    )
    .bind(task_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut pending_proposals = Vec::with_capacity(prop_rows.len());
    for row in &prop_rows {
        let keep_raw: String = row.try_get("keep_children")?;
        let shared_raw: String = row.try_get("shared_child_ids")?;
        pending_proposals.push(OverviewProposalRecord {
            proposal_id: row.try_get("proposal_id")?,
            task_id: row.try_get("task_id")?,
            target_node_id: row.try_get("target_node_id")?,
            proposer_member: row.try_get("proposer_member")?,
            proposer_model_id: row.try_get("proposer_model_id")?,
            proposer_model_family: row.try_get("proposer_model_family")?,
            proposer_harness: row.try_get("proposer_harness")?,
            proposer_tier: row.try_get("proposer_tier")?,
            status: row.try_get("status")?,
            keep_children: decode_json_vec(&keep_raw)?,
            shared_child_ids: decode_json_vec(&shared_raw)?,
            child_specs: row.try_get("child_specs")?,
            glue_proof: row.try_get("glue_proof")?,
            glue_helpers: row.try_get("glue_helpers")?,
            rationale: row.try_get("rationale")?,
            target_version: row.try_get("target_version")?,
            reviewed_by: row.try_get("reviewed_by")?,
            review_note: row.try_get("review_note")?,
            reviewed_at: row.try_get("reviewed_at")?,
            created_at: row.try_get("created_at")?,
            seq: row.try_get("seq")?,
        });
    }

    let cache_rows = sqlx::query(
        "WITH ranked AS (
             SELECT c.id, c.node_id, c.version, c.failure_class, c.strategy_fingerprint,
                    c.tried_approach, c.lean_error_digest, c.verifiable_fact, c.recommended_action,
                    c.member_key, c.model_family, c.compiler_fact, c.compiler_digest,
                    c.count_counterexample,
                    ROW_NUMBER() OVER (PARTITION BY c.node_id ORDER BY c.id DESC) AS rn
             FROM negative_cache c
             JOIN nodes n ON n.node_id = c.node_id AND n.version = c.version
             WHERE n.task_id = $1
         )
         SELECT id, node_id, version, failure_class, strategy_fingerprint,
                tried_approach, lean_error_digest, verifiable_fact, recommended_action,
                member_key, model_family, compiler_fact, compiler_digest,
                count_counterexample
         FROM ranked
         WHERE rn <= 50 OR count_counterexample IS NOT NULL
         ORDER BY id DESC",
    )
    .bind(task_id)
    .fetch_all(&mut *tx)
    .await?;
    let negative_cache = cache_rows
        .iter()
        .map(decode_negative_cache)
        .collect::<Result<_, _>>()?;

    tx.commit().await?;
    Ok(Some(TaskOverviewBundle {
        single_file_recovery: task_row.try_get("single_file_recovery")?,
        task,
        nodes,
        shared_edges,
        recent_notes,
        failure_history,
        failure_aggregates,
        pending_proposals,
        negative_cache,
        exploration,
    }))
}
