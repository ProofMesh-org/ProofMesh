//! Cross-process PostgreSQL `LISTEN/NOTIFY` wakeup channel built on `sqlx::postgres::PgListener`.

use crate::{DataError, PgPoolHandle};
use pm_domain::QueueEvent;
use sqlx::{postgres::PgListener, PgConnection};
use std::time::Duration;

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

/// Cross-process queue event listener backed by `sqlx::postgres::PgListener`.
///
/// Reuses the workspace's single `PgPoolHandle` (no second PG driver) and combines
/// instant `LISTEN/NOTIFY` delivery with a bounded fallback poll timeout.
pub struct PgQueueNotifier {
    pool: PgPoolHandle,
    listener: PgListener,
    channel: String,
    fallback_poll: Duration,
}

impl PgQueueNotifier {
    pub async fn connect(
        pool: &PgPoolHandle,
        channel: impl Into<String>,
        fallback_poll: Duration,
    ) -> Result<Self, DataError> {
        let channel = channel.into();
        let mut listener = PgListener::connect_with(pool.pool()).await?;
        // A short fallback timeout must never cancel a pool acquire or LISTEN.
        // Surface disconnects to the Host, which reconnects outside the poll budget.
        listener.eager_reconnect(false);
        listener.listen(&channel).await?;
        Ok(Self {
            pool: pool.clone(),
            listener,
            channel,
            fallback_poll,
        })
    }

    pub fn channel(&self) -> &str {
        &self.channel
    }

    /// Emit a notification directly via the shared pool.
    pub async fn notify(&self, payload: &str) -> Result<(), DataError> {
        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(&self.channel)
            .bind(payload)
            .execute(self.pool.pool())
            .await?;
        Ok(())
    }

    /// Returns `Ok(None)` only for a quiet interval. On error, drop this listener
    /// and reconnect with backoff instead of reusing the disconnected session.
    pub async fn wait_for_event(&mut self) -> Result<Option<QueueEvent>, DataError> {
        match tokio::time::timeout(self.fallback_poll, self.listener.try_recv()).await {
            Ok(Ok(Some(notification))) => Ok(Some(QueueEvent {
                channel: notification.channel().to_string(),
                payload: notification.payload().to_string(),
            })),
            Ok(Ok(None)) => Err(DataError::Unavailable("queue listener disconnected".into())),
            Ok(Err(err)) => Err(err.into()),
            Err(_) => Ok(None),
        }
    }
}
