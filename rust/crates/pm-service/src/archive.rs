//! Event outbox delivery and repeatable-read replay service (`C-055`).
//!
//! Isolates `pm-host/src/archive/{delivery,replay}.rs` and `main.rs` from
//! direct `pm_data::event_outbox` and `PgPoolHandle` calls.

pub use pm_data::event_outbox::Delivery;
use pm_data::{DataError, EventOutboxRepository, OutboxReplayCursor};
pub use pm_domain::event_stream::{Record, ReplayRange};
use pm_domain::DomainError;
use std::sync::Arc;

/// Active repeatable-read replay cursor owned by the service boundary.
pub struct OutboxReplaySession {
    cursor: Box<dyn OutboxReplayCursor>,
}

impl OutboxReplaySession {
    pub async fn next_page(&mut self) -> Result<Vec<(i64, Record)>, DomainError> {
        self.cursor.next_page().await.map_err(DataError::into_domain)
    }

    pub async fn close(self) -> Result<(), DomainError> {
        self.cursor.close().await.map_err(DataError::into_domain)
    }
}

/// Service boundary for leasing, acknowledging, retrying, and replaying outbox events.
#[derive(Clone)]
pub struct EventOutboxService {
    repo: Arc<dyn EventOutboxRepository>,
}

impl EventOutboxService {
    pub fn new(repo: Arc<dyn EventOutboxRepository>) -> Self {
        Self { repo }
    }

    pub async fn claim_deliveries(&self, limit: u16) -> Result<Vec<Delivery>, DomainError> {
        self.repo
            .claim_deliveries(limit)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn acknowledge_delivery(&self, delivery: Delivery) -> Result<bool, DomainError> {
        self.repo
            .acknowledge_delivery(delivery)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn retry_delivery(&self, delivery: Delivery) -> Result<bool, DomainError> {
        self.repo
            .retry_delivery(delivery)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn open_replay(&self, range: ReplayRange) -> Result<OutboxReplaySession, DomainError> {
        let cursor = self
            .repo
            .open_replay(range)
            .await
            .map_err(DataError::into_domain)?;
        Ok(OutboxReplaySession { cursor })
    }
}
