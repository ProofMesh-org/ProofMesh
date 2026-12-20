//! PostgreSQL `pg_notify` channel helpers for transactional queue/lease events.

use crate::DataError;
use sqlx::PgConnection;

/// Default PostgreSQL `LISTEN/NOTIFY` channel for queue state transitions.
pub const QUEUE_NOTIFY_CHANNEL: &str = "proofmesh_queue_events";

/// Build a schema-scoped valid PostgreSQL identifier channel name when possible.
pub fn queue_channel_for_schema(schema: Option<&str>) -> String {
    match schema {
        Some(name) if !name.is_empty() && name.len() + 4 <= 63 => format!("pmq_{name}"),
        _ => QUEUE_NOTIFY_CHANNEL.to_string(),
    }
}

/// Emit a parameterized `pg_notify` inside an existing transaction or connection.
///
/// PostgreSQL delivers notifications only after the surrounding transaction commits.
pub async fn emit_notify(
    conn: &mut PgConnection,
    channel: &str,
    payload: &str,
) -> Result<(), DataError> {
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(channel)
        .bind(payload)
        .execute(conn)
        .await?;
    Ok(())
}
