use super::*;
use std::sync::{Arc, Mutex};
use tracing::instrument::WithSubscriber;

#[derive(Clone, Default)]
struct CheckpointCapture {
    events: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl CheckpointCapture {
    fn take_events(&self) -> Vec<serde_json::Value> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
}

struct CheckpointVisitor {
    checkpoint_json: Option<String>,
}

impl tracing::field::Visit for CheckpointVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "checkpoint_json" {
            self.checkpoint_json = Some(format!("{value:?}"));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "checkpoint_json" {
            self.checkpoint_json = Some(value.to_owned());
        }
    }
}

impl tracing::Subscriber for CheckpointCapture {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == CHECKPOINT_TARGET
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().target() != CHECKPOINT_TARGET {
            return;
        }
        let mut visitor = CheckpointVisitor {
            checkpoint_json: None,
        };
        event.record(&mut visitor);
        if let Some(raw) = visitor.checkpoint_json {
            let trimmed = raw.trim_matches('"');
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw)
                .or_else(|_| serde_json::from_str::<serde_json::Value>(trimmed))
            {
                self.events.lock().unwrap().push(parsed);
            }
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

async fn seed_leased_nodes(db: &sqlx::PgPool, task_id: &str) {
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
         VALUES ($1, 'GenMod', 'True', '[]', 'mock')",
    )
    .bind(task_id)
    .execute(db)
    .await
    .unwrap();

    for suffix in ["a", "b"] {
        let node_id = format!("{task_id}-node-{suffix}");
        let agent = format!("Agent-{suffix}");
        sqlx::query(
            "INSERT INTO nodes(node_id, task_id, statement, imports, status, claimed_by, lease_expires_at)
             VALUES ($1, $2, 'True', '[]', 'LEASED', $3, 9000.0)",
        )
        .bind(&node_id)
        .bind(task_id)
        .bind(&agent)
        .execute(db)
        .await
        .unwrap();
    }
}

async fn wait_for_blocked_pid(db: &sqlx::PgPool, holder_pid: i32) -> i32 {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(pid) = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity
                 WHERE $1 = ANY(pg_blocking_pids(pid))
                 LIMIT 1",
            )
            .bind(holder_pid)
            .fetch_optional(db)
            .await
            .unwrap()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("timed out waiting for transaction to block on holder_pid")
}

// Preserve the notice_generation:: prefix for both tests.
include!("notice_generation/concurrent.rs");
include!("notice_generation/stale.rs");
