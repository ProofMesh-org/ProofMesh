//! Read-only task scope and overview queries (`pm-data::repo::nodes::overview`).

use super::decode_json_vec;
use crate::{repo::rows::DecodeRow, DataError, PgRepositories};
use pm_domain::*;
use sqlx::Row;

pub(super) async fn get_task_scope(
    repo: &PgRepositories,
    task_id: &str,
) -> Result<Option<TaskScopeRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let row = sqlx::query(
        "SELECT task_id, module_name, status, backend, priority, tags, dispatch_enabled,
                allowed_imports, trusted_module_versions, overlay_pins
         FROM tasks WHERE task_id = $1",
    )
    .bind(task_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let tags_raw: String = row.try_get("tags")?;
    let allowed_raw: String = row.try_get("allowed_imports")?;
    Ok(Some(TaskScopeRecord {
        task_id: row.try_get("task_id")?,
        module_name: row.try_get("module_name")?,
        status: row.try_get("status")?,
        backend: row.try_get("backend")?,
        priority: row.try_get("priority")?,
        tags: decode_json_vec(&tags_raw)?,
        dispatch_enabled: row.try_get::<i32, _>("dispatch_enabled")? != 0,
        allowed_imports: decode_json_vec(&allowed_raw)?,
        trusted_module_versions: row.try_get("trusted_module_versions")?,
        overlay_pins: row.try_get("overlay_pins")?,
    }))
}

fn escape_like_pattern(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

pub(super) async fn search_verified_lemmas(
    repo: &PgRepositories,
    query: &SearchVerifiedLemmasQuery,
) -> Result<Vec<VerifiedLemmaRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let token_patterns: Vec<String> = query
        .tokens
        .iter()
        .map(|tok| escape_like_pattern(tok))
        .collect();
    let rows = sqlx::query(
        "SELECT n.task_id, t.module_name, t.status AS task_status, t.tags,
                n.node_id, (n.parent_node_id IS NULL) AS is_root,
                n.statement, n.imports, n.contributor,
                CASE WHEN $5::boolean THEN COALESCE(n.verified_body, '') ELSE '' END AS verified_body
         FROM nodes n
         JOIN tasks t ON t.task_id = n.task_id
         WHERE n.status = 'VERIFIED'
           AND t.status <> 'ARCHIVED'
           AND ($1::text IS NULL OR n.task_id = $1)
           AND ($2::boolean = FALSE OR t.status IN ('MERGED', 'GOLDBACH_PROVED'))
           AND ($4::text IS NULL OR EXISTS (
               SELECT 1 FROM jsonb_array_elements_text(
                   CASE WHEN jsonb_typeof(pm_json_extract_jsonb(t.tags, '$')) = 'array'
                        THEN pm_json_extract_jsonb(t.tags, '$')
                        ELSE '[]'::jsonb END
               ) AS tag(value)
               WHERE lower(tag.value) = lower($4)
           ))
           AND NOT EXISTS (
               SELECT 1 FROM unnest($3::text[]) AS tok
               WHERE NOT (
                   n.statement ILIKE tok ESCAPE '\\'
                   OR n.node_id ILIKE tok ESCAPE '\\'
                   OR n.task_id ILIKE tok ESCAPE '\\'
                   OR t.module_name ILIKE tok ESCAPE '\\'
                   OR t.tags ILIKE tok ESCAPE '\\'
               )
           )
         ORDER BY
           (EXISTS (
               SELECT 1 FROM jsonb_array_elements_text(
                   CASE WHEN jsonb_typeof(pm_json_extract_jsonb(t.tags, '$')) = 'array'
                        THEN pm_json_extract_jsonb(t.tags, '$')
                        ELSE '[]'::jsonb END
               ) AS tag(value)
               WHERE lower(tag.value) = 'tool-kit'
           )) DESC,
           (t.status IN ('MERGED', 'GOLDBACH_PROVED')) DESC,
           (n.parent_node_id IS NULL) DESC,
           n.task_id ASC,
           n.seq ASC
         LIMIT $6",
    )
    .bind(query.task_id.as_deref())
    .bind(query.only_merged)
    .bind(&token_patterns)
    .bind(query.tag.as_deref())
    .bind(query.include_proof)
    .bind(query.candidate_limit.clamp(1, 500))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let tags_raw: String = row.try_get("tags")?;
        let imports_raw: String = row.try_get("imports")?;
        items.push(VerifiedLemmaRecord {
            task_id: row.try_get("task_id")?,
            module_name: row.try_get("module_name")?,
            task_status: row.try_get("task_status")?,
            tags: decode_json_vec(&tags_raw)?,
            node_id: row.try_get("node_id")?,
            is_root: row.try_get("is_root")?,
            statement: row.try_get("statement")?,
            imports: decode_json_vec(&imports_raw)?,
            contributor: row.try_get("contributor")?,
            verified_body: row.try_get("verified_body")?,
        });
    }
    Ok(items)
}

async fn current_failures(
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

fn decode_negative_cache(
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

pub(super) async fn list_failure_history(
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

pub(super) async fn get_task_overview_bundle(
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

    let focus_paused: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM task_notes
            WHERE task_id = $1 AND author_role = 'host' AND kind = 'goldbach_focus_paused'
        )",
    )
    .bind(task_id)
    .fetch_one(&mut *tx)
    .await?;

    let exp_row = sqlx::query(
        "SELECT enabled, max_active, draft_limit, drafts_used
         FROM exploration_settings WHERE task_id = $1",
    )
    .bind(task_id)
    .fetch_optional(&mut *tx)
    .await?;
    let exploration = match exp_row {
        Some(r) => {
            let unresolved_decisions: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM exploration_decisions
                 WHERE task_id = $1 AND resolved_by IS NULL",
            )
            .bind(task_id)
            .fetch_one(&mut *tx)
            .await?;
            let pending_candidates: i64 = sqlx::query_scalar(PENDING_CANDIDATES_COUNT)
                .bind(task_id)
                .bind(now)
                .fetch_one(&mut *tx)
                .await?;
            Some(OverviewExplorationSettings {
                enabled: r.try_get::<i32, _>("enabled")? != 0,
                max_active: r.try_get("max_active")?,
                draft_limit: r.try_get("draft_limit")?,
                drafts_used: r.try_get("drafts_used")?,
                pending_decisions: unresolved_decisions + pending_candidates,
            })
        }
        None => None,
    };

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
        task,
        nodes,
        shared_edges,
        recent_notes,
        failure_history,
        failure_aggregates,
        pending_proposals,
        negative_cache,
        focus_paused,
        exploration,
    }))
}

const PENDING_CANDIDATES_COUNT: &str = r"
SELECT count(*)
FROM explorations w
JOIN exploration_events e USING(work_id)
JOIN nodes n ON n.node_id = w.node_id
JOIN tasks t ON t.task_id = w.task_id
JOIN exploration_settings s ON s.task_id = w.task_id
WHERE w.task_id = $1
  AND (
      w.status IN ('CANDIDATE', 'OPEN', 'BUDGET_EXHAUSTED')
      OR (
          w.status = 'LEASED'
          AND (
              CASE WHEN w.expires_at IS NULL THEN NULL
                   ELSE LEAST(w.expires_at, COALESCE(CASE WHEN w.operations <> '[]' THEN w.created_at + 60.0 * w.minutes END, w.expires_at))
              END
          ) <= $2
      )
  )
  AND e.epoch = w.epoch
  AND s.enabled <> 0
  AND (
      t.status = 'ACTIVE'
      OR (
          t.status = 'GOLDBACH_STANDBY'
          AND NOT (
              EXISTS (SELECT 1 FROM exploration_events origin WHERE origin.work_id = w.work_id AND origin.kind = 'goldbach_issued')
              OR (w.planner_agent = 'goldbach-gateway:auto' AND w.delegated_by <> 'goldbach-gateway')
          )
      )
  )
  AND n.version = w.version
  AND n.status NOT IN ('VERIFIED', 'PRUNED')
  AND e.kind = 'candidate'
  AND e.event_id = (
      SELECT MAX(v.event_id) FROM exploration_events v WHERE v.work_id = e.work_id AND v.kind = 'candidate'
  )
  AND NOT EXISTS (
      SELECT 1 FROM exploration_events r
      WHERE r.work_id = e.work_id AND r.source_event = e.event_id
        AND r.kind IN ('candidate_returned', 'candidate_rejected', 'adopted')
  )
  AND NOT EXISTS (
      SELECT 1
      FROM pm_json_each(e.candidate, '$.ancestor_versions') frozen
      LEFT JOIN nodes actual ON actual.node_id = frozen.key
      WHERE actual.version::text IS DISTINCT FROM frozen.value
         OR actual.status IN ('VERIFIED', 'PRUNED')
  )
  AND NOT EXISTS (
      SELECT 1 FROM nodes child
      WHERE child.parent_node_id = pm_json_text(e.candidate, '$.target_node_id')
        AND child.status <> 'PRUNED'
        AND child.node_id NOT IN (
            SELECT value FROM pm_json_each(e.candidate, '$.keep_children')
            WHERE value IS NOT NULL
        )
  )";
