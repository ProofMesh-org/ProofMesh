use super::*;
use sqlx::{postgres::PgRow, Row};

pub(super) async fn load(db: &mut PgConnection) -> Result<ContributionInputs, DataError> {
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
        nodes: list(db, sqlx::query("SELECT node_id,parent_node_id,version,status,difficulty,contributor,model_id,harness,
            statement,verified_body,verified_helpers,glue_proof,glue_helpers FROM nodes ORDER BY seq,node_id")).await?,
        sessions: list(db, sqlx::query("SELECT task_id,node_id,node_version,member_key,model_id,harness,active_seconds,
            verify_calls,compile_ms,saved_checkpoint,reported_input_tokens::text,reported_output_tokens::text,
            reported_total_tokens::text,outcome FROM contribution_sessions ORDER BY session_id")).await?,
        events: list(db, sqlx::query(&events)).await?,
    })
}

impl DecodeRow for ContributionNode {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            node_id: row.try_get("node_id")?,
            parent_node_id: row.try_get("parent_node_id")?,
            version: row.try_get("version")?,
            status: row.try_get("status")?,
            difficulty: row.try_get("difficulty")?,
            contributor: row.try_get("contributor")?,
            model_id: row.try_get("model_id")?,
            harness: row.try_get("harness")?,
            statement: row.try_get("statement")?,
            verified_body: row.try_get("verified_body")?,
            verified_helpers: row.try_get("verified_helpers")?,
            glue_proof: row.try_get("glue_proof")?,
            glue_helpers: row.try_get("glue_helpers")?,
        })
    }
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
