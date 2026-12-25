//! Bounded blocking archive I/O stays off the async runtime and outside SQL locks.
use super::{Archive, Receipt};
use pm_domain::DomainError;
use pm_service::EventOutboxService;
use std::sync::{Arc, Mutex};

/// One bounded batch. A caller must pace batches, including empty ones.
pub async fn drain_batch(
    outbox: &EventOutboxService,
    archive: Arc<Mutex<Archive>>,
    limit: u16,
) -> Result<usize, DomainError> {
    let mut acknowledged = 0;
    for delivery in outbox.claim_deliveries(limit).await? {
        let Some(record) = delivery.record.as_ref() else {
            outbox.retry_delivery(delivery).await?;
            continue;
        };
        let sink = archive.clone();
        let line = record.json_line();
        let durable = tokio::task::spawn_blocking(move || {
            let Ok(mut writer) = sink.lock() else {
                return false;
            };
            matches!(
                writer.append(line.as_bytes()),
                Ok(Receipt::Stored | Receipt::Reserved)
            )
        })
        .await
        .unwrap_or(false);
        if durable {
            acknowledged += usize::from(outbox.acknowledge_delivery(delivery).await?);
        } else {
            outbox.retry_delivery(delivery).await?;
        }
    }
    Ok(acknowledged)
}
