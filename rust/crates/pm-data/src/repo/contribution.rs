use super::*;
use sqlx::{postgres::PgRow, Row};

pub(super) async fn load(
    db: &mut PgConnection,
    cache: &live_cache::LiveCache,
) -> Result<ContributionInputs, DataError> {
    // Legacy `exploration_*` tables were dropped in migration 0038 (DEC-22 Option A).
    Ok(ContributionInputs {
        nodes: cache.nodes(db).await?,
        sessions: list(db, sqlx::query("SELECT task_id,node_id,node_version,member_key,model_id,harness,active_seconds,
            verify_calls,compile_ms,saved_checkpoint,reported_input_tokens::text,reported_output_tokens::text,
            reported_total_tokens::text,outcome FROM contribution_sessions ORDER BY session_id")).await?,
        events: Vec::new(),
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
            ..Default::default()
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
