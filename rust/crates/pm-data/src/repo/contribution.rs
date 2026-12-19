use super::*;
use sqlx::{postgres::PgRow, Row};
use std::collections::HashSet;

const NODE_LINE_FETCH_CHUNK: usize = 64;

const NODES_META: &str = "
SELECT node_id, parent_node_id, version, status, difficulty, contributor, model_id, harness,
    statement, ctid::text AS row_ctid, xmin::text AS row_xmin,
    CASE
        WHEN status = 'VERIFIED' AND contributor IS NOT NULL THEN
            octet_length(coalesce(verified_body, ''))::bigint
            + octet_length(coalesce(verified_helpers, ''))::bigint
        WHEN status = 'DECOMPOSED' AND contributor IS NOT NULL THEN
            octet_length(coalesce(glue_proof, ''))::bigint
            + octet_length(coalesce(glue_helpers, ''))::bigint
        ELSE 0::bigint
    END AS proof_bytes
FROM nodes ORDER BY seq, node_id";

struct NodeLineMiss {
    index: usize,
    node_id: String,
    ctid: String,
    xmin: String,
    bytes: i64,
    is_verified: bool,
}

pub(super) async fn load(
    db: &mut PgConnection,
    line_cache: &Mutex<HashMap<String, CachedRow<usize>>>,
) -> Result<ContributionInputs, DataError> {
    // Migration 5 adds both attribution columns atomically. Probe the schema once
    // per snapshot so pre-migration reads do not have to serialize whole event rows.
    let attributed: bool = sqlx::query_scalar(
        "SELECT count(*) = 2 FROM pg_attribute
        WHERE attrelid = 'exploration_events'::regclass AND NOT attisdropped
          AND attname IN ('model_id', 'harness')",
    )
    .fetch_one(&mut *db)
    .await?;
    let attribution = if attributed {
        "e.model_id, e.harness"
    } else {
        "NULL::text AS model_id, NULL::text AS harness"
    };
    let events = format!(
        "SELECT e.operator, e.kind, coalesce(e.tokens_used,0)::text AS tokens_used, {attribution}
        FROM exploration_events e JOIN explorations w USING(work_id) ORDER BY e.event_id"
    );
    Ok(ContributionInputs {
        nodes: load_nodes(db, line_cache).await?,
        sessions: list(db, sqlx::query("SELECT task_id,node_id,node_version,member_key,model_id,harness,active_seconds,
            verify_calls,compile_ms,saved_checkpoint,reported_input_tokens::text,reported_output_tokens::text,
            reported_total_tokens::text,outcome FROM contribution_sessions ORDER BY session_id")).await?,
        events: list(db, sqlx::query(&events)).await?,
    })
}

async fn load_nodes(
    db: &mut PgConnection,
    line_cache: &Mutex<HashMap<String, CachedRow<usize>>>,
) -> Result<Vec<ContributionNode>, DataError> {
    let raw_rows = sqlx::query(NODES_META).fetch_all(&mut *db).await?;
    let mut nodes = Vec::with_capacity(raw_rows.len());
    let mut misses = Vec::new();
    {
        let guard = line_cache.lock().unwrap_or_else(|e| e.into_inner());
        for row in raw_rows {
            let node_id: String = row.try_get("node_id")?;
            let status: String = row.try_get("status")?;
            let contributor: Option<String> = row.try_get("contributor")?;
            let proof_bytes: i64 = row.try_get("proof_bytes")?;
            let counted = contributor.is_some()
                && proof_bytes > 0
                && matches!(status.as_str(), "VERIFIED" | "DECOMPOSED");
            let proof_lines = if !counted {
                Some(0)
            } else {
                let ctid: String = row.try_get("row_ctid")?;
                let xmin: String = row.try_get("row_xmin")?;
                match guard.get(&node_id) {
                    Some(hit) if hit.matches(&ctid, &xmin, proof_bytes) => Some(hit.value),
                    _ => {
                        misses.push(NodeLineMiss {
                            index: nodes.len(),
                            node_id: node_id.clone(),
                            ctid,
                            xmin,
                            bytes: proof_bytes,
                            is_verified: status == "VERIFIED",
                        });
                        None
                    }
                }
            };
            nodes.push(ContributionNode {
                node_id,
                parent_node_id: row.try_get("parent_node_id")?,
                version: row.try_get("version")?,
                status,
                difficulty: row.try_get("difficulty")?,
                contributor,
                model_id: row.try_get("model_id")?,
                harness: row.try_get("harness")?,
                statement: row.try_get("statement")?,
                verified_body: None,
                verified_helpers: String::new(),
                glue_proof: None,
                glue_helpers: String::new(),
                proof_lines,
            });
        }
    }
    let mut updates = Vec::with_capacity(misses.len());
    for chunk in misses.chunks(NODE_LINE_FETCH_CHUNK) {
        let ids: Vec<String> = chunk.iter().map(|m| m.node_id.clone()).collect();
        let fetched = sqlx::query(
            "SELECT node_id, verified_body, verified_helpers, glue_proof, glue_helpers
             FROM nodes WHERE node_id = ANY($1::text[])",
        )
        .bind(&ids)
        .fetch_all(&mut *db)
        .await?;
        let mut by_id = HashMap::with_capacity(fetched.len());
        for row in fetched {
            let id: String = row.try_get("node_id")?;
            let vb: Option<String> = row.try_get("verified_body")?;
            let vh: String = row.try_get("verified_helpers")?;
            let gp: Option<String> = row.try_get("glue_proof")?;
            let gh: String = row.try_get("glue_helpers")?;
            by_id.insert(id, (vb, vh, gp, gh));
        }
        for miss in chunk {
            let lines = match by_id.get(&miss.node_id) {
                Some((vb, vh, _, _)) if miss.is_verified => {
                    count_proof_lines(vb.as_deref().unwrap_or_default()) + count_proof_lines(vh)
                }
                Some((_, _, gp, gh)) => {
                    count_proof_lines(gp.as_deref().unwrap_or_default()) + count_proof_lines(gh)
                }
                None => 0,
            };
            nodes[miss.index].proof_lines = Some(lines);
            updates.push((
                miss.node_id.clone(),
                CachedRow {
                    ctid: miss.ctid.clone(),
                    xmin: miss.xmin.clone(),
                    bytes: miss.bytes,
                    value: lines,
                },
            ));
        }
    }
    {
        let mut guard = line_cache.lock().unwrap_or_else(|e| e.into_inner());
        for (id, entry) in updates {
            guard.insert(id, entry);
        }
        if guard.len() > nodes.len() {
            let live_ids: HashSet<&str> = nodes.iter().map(|n| n.node_id.as_str()).collect();
            guard.retain(|id, _| live_ids.contains(id.as_str()));
        }
    }
    Ok(nodes)
}
impl DecodeRow for ContributionSession {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            task_id: row.try_get("task_id")?,
            node_id: row.try_get("node_id")?,
            node_version: row.try_get("node_version")?,
            member_key: row.try_get("member_key")?,
            model_id: row.try_get("model_id")?,
            harness: row.try_get("harness")?,
            active_seconds: row.try_get("active_seconds")?,
            verify_calls: row.try_get("verify_calls")?,
            compile_ms: row.try_get("compile_ms")?,
            saved_checkpoint: row.try_get::<i32, _>("saved_checkpoint")? != 0,
            reported_input_tokens: rows::token_count(row, "reported_input_tokens")?,
            reported_output_tokens: rows::token_count(row, "reported_output_tokens")?,
            reported_total_tokens: rows::token_count(row, "reported_total_tokens")?,
            outcome: row.try_get("outcome")?,
        })
    }
}
impl DecodeRow for ContributionEvent {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            model_id: row.try_get("model_id")?,
            harness: row.try_get("harness")?,
            operator: row.try_get("operator")?,
            kind: row.try_get("kind")?,
            tokens_used: rows::token_count(row, "tokens_used")?,
        })
    }
}
