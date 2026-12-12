//! Bounded blocking archive I/O stays off the async runtime and outside SQL locks.
use super::{Archive, Receipt};
use pm_data::{event_outbox::Delivery, DataError, PgPoolHandle};
use std::sync::{Arc, Mutex};

/// One bounded batch. A caller must pace batches, including empty ones.
pub async fn drain_batch(
    pool: &PgPoolHandle,
    archive: Arc<Mutex<Archive>>,
    limit: u16,
) -> Result<usize, DataError> {
    let mut acknowledged = 0;
    for delivery in Delivery::claim(pool, limit).await? {
        let Some(record) = delivery.record.as_ref() else {
            delivery.retry(pool).await?;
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
            acknowledged += usize::from(delivery.acknowledge(pool).await?);
        } else {
            delivery.retry(pool).await?;
        }
    }
    Ok(acknowledged)
}
