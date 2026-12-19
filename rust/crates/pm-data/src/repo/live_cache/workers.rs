use super::*;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::Row;

const MAX_CACHED_WORKERS: usize = 2_048;
const MAX_COMPACT_BYTES: usize = 8 * 1024;
const BATCH: usize = 32;

// Leave small or legacy inventories inline. Dynamic health and ownership
// fields are always read from PostgreSQL, even on a projection cache hit.
const METADATA: &str = "
SELECT worker_id, trusted, member_id, backend, worker_version, max_concurrency, active_jobs,
       CASE WHEN octet_length(capabilities) > 4096 THEN '' ELSE capabilities END AS capabilities_json,
       CASE WHEN octet_length(capabilities) > 4096
            THEN concat_ws('/', tableoid, ctid, xmin, octet_length(capabilities))
       END AS inventory_version,
       last_heartbeat_at, memory_tier, available_memory_bytes, hardware, hardware_at,
       jobs_completed, jobs_failed, jobs_failed_env, jobs_failed_resource, jobs_failed_transport,
       total_compile_ms, cooldown_until, manual_cooldown_until
FROM verifier_workers ORDER BY worker_id";

// A heartbeat can change the tuple without changing the inventory. Only
// compare stored bytes for changed rows with a previous compact projection.
// A NULL body means this exact inventory was already counted by the Host.
const INVENTORIES: &str = "
SELECT w.worker_id, CASE
    WHEN octet_length(wanted.digest)=0 THEN w.capabilities
    WHEN sha256(convert_to(w.capabilities,'UTF8')) <> wanted.digest THEN w.capabilities
    END AS body
FROM unnest($1::text[], $2::bytea[]) WITH ORDINALITY AS wanted(id,digest,position)
JOIN verifier_workers w ON w.worker_id=wanted.id ORDER BY wanted.position";

#[derive(Debug, Clone)]
pub(super) struct Inventory {
    digest: Vec<u8>,
    json: String,
    counts: LiveInventoryCounts,
}

impl Inventory {
    fn compact(text: &str) -> Option<Self> {
        let mut caps: Value = serde_json::from_str(text).ok()?;
        let counts = LiveInventoryCounts::from_capabilities(&caps);
        let fields = caps.as_object_mut()?;
        for key in [
            "modules",
            "l2_modules",
            "certificate_modules",
            "module_builds",
            "l2_module_builds",
            "certificate_module_builds",
        ] {
            fields.remove(key);
        }
        if let Some(overlays) = fields
            .get_mut("cached_overlays")
            .and_then(Value::as_array_mut)
        {
            overlays.truncate(8);
        }
        let json = caps.to_string();
        (json.len() <= MAX_COMPACT_BYTES).then(|| Self {
            digest: Sha256::digest(text.as_bytes()).to_vec(),
            json,
            counts,
        })
    }

    fn apply(&self, worker: &mut VerifierWorkerRecord) {
        worker.capabilities_json.clone_from(&self.json);
        worker.live_inventory = Some(self.counts);
    }
}

impl LiveCache {
    pub(in crate::repo) async fn workers(
        &self,
        db: &mut PgConnection,
    ) -> Result<Vec<VerifierWorkerRecord>, DataError> {
        let rows = sqlx::query(METADATA).fetch_all(&mut *db).await?;
        let old = current(&self.inventories);
        let mut next = Snapshot::new();
        let mut workers = Vec::with_capacity(rows.len());
        let mut misses = Vec::new();
        for row in rows {
            let mut worker = VerifierWorkerRecord::decode(&row)?;
            if let Some(version) = row.try_get::<Option<String>, _>("inventory_version")? {
                if let Some(hit) = old.get(&worker.worker_id).filter(|e| e.matches(&version)) {
                    hit.value.apply(&mut worker);
                    next.insert(worker.worker_id.clone(), hit.clone());
                } else {
                    misses.push((workers.len(), version));
                }
            }
            workers.push(worker);
        }
        for batch in misses.chunks(BATCH) {
            let ids: Vec<_> = batch
                .iter()
                .map(|(i, _)| workers[*i].worker_id.as_str())
                .collect();
            let digests: Vec<_> = ids
                .iter()
                .map(|id| {
                    old.get(*id)
                        .map(|e| e.value.digest.as_slice())
                        .unwrap_or_default()
                })
                .collect();
            let rows = sqlx::query(INVENTORIES)
                .bind(ids)
                .bind(digests)
                .fetch_all(&mut *db)
                .await?;
            if rows.len() != batch.len() {
                return Err(DataError::Decode(
                    "missing inventory in live snapshot".into(),
                ));
            }
            for (row, (i, version)) in rows.into_iter().zip(batch) {
                let worker = &mut workers[*i];
                if row.try_get::<&str, _>("worker_id")? != worker.worker_id {
                    return Err(DataError::Decode("unexpected inventory order".into()));
                }
                let value = match row.try_get::<Option<&str>, _>("body")? {
                    Some(text) => {
                        let Some(value) = Inventory::compact(text) else {
                            // Preserve previous decoding errors and oversized legacy data.
                            worker.capabilities_json = text.to_owned();
                            continue;
                        };
                        value
                    }
                    None => old
                        .get(&worker.worker_id)
                        .ok_or_else(|| DataError::Decode("missing previous inventory".into()))?
                        .value
                        .clone(),
                };
                value.apply(worker);
                if next.len() < MAX_CACHED_WORKERS {
                    next.insert(worker.worker_id.clone(), Entry::new(version.clone(), value));
                }
            }
        }
        replace(&self.inventories, next);
        Ok(workers)
    }
}
