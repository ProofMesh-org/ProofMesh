use super::*;
use sha2::{Digest, Sha256};
use sqlx::Row;

const MAX_CACHED_NODES: usize = 32_768;
const BATCH: usize = 64;
const CHECK_INTERVAL: Duration = Duration::from_secs(600);

// Only the two source fields selected by the contribution scorer can affect the
// count. An in-place correction may have the same byte length and node version.
const METADATA: &str = "
SELECT node_id, parent_node_id, version, status, difficulty, contributor,
       model_id, harness, statement, xmin::text::bigint AS source_writer,
       CASE WHEN contributor IS NOT NULL AND status IN ('VERIFIED','DECOMPOSED')
            THEN concat_ws('/', tableoid, ctid, xmin, version, status)
       END AS source_version
FROM nodes ORDER BY seq, node_id";

const BODIES: &str = "
SELECT n.node_id,
    CASE WHEN n.status='VERIFIED' THEN n.verified_body ELSE n.glue_proof END AS proof,
    CASE WHEN n.status='VERIFIED' THEN n.verified_helpers ELSE n.glue_helpers END AS helpers
FROM unnest($1::text[]) WITH ORDINALITY AS wanted(id, position)
JOIN nodes n ON n.node_id=wanted.id ORDER BY wanted.position";

// Do not hash the corpus on every metadata read. A periodic check only returns
// the two independent UTF-8 digests, so moving bytes across fields is detected.
const FINGERPRINTS: &str = "
SELECT node_id,
    sha256(convert_to(coalesce(CASE WHEN status='VERIFIED' THEN verified_body ELSE glue_proof END, ''), 'UTF8'))
    || sha256(convert_to(CASE WHEN status='VERIFIED' THEN verified_helpers ELSE glue_helpers END, 'UTF8'))
FROM nodes WHERE node_id = ANY($1::text[])";

fn fingerprint(proof: &str, helpers: &str) -> [u8; 64] {
    let mut bytes = [0; 64];
    bytes[..32].copy_from_slice(&Sha256::digest(proof.as_bytes()));
    bytes[32..].copy_from_slice(&Sha256::digest(helpers.as_bytes()));
    bytes
}

impl LiveCache {
    pub(in crate::repo) async fn nodes(
        &self,
        db: &mut PgConnection,
    ) -> Result<Vec<ContributionNode>, DataError> {
        let rows = sqlx::query(METADATA).fetch_all(&mut *db).await?;
        let scope = Scope::read(db).await?;
        let old = self.current();
        let now = Instant::now();
        let check = old
            .last_check
            .is_none_or(|t| now.duration_since(t) >= CHECK_INTERVAL);
        let mut next = Snapshot {
            scope,
            last_check: if check { Some(now) } else { old.last_check },
            ..Default::default()
        };
        let mut nodes = Vec::with_capacity(rows.len());
        let mut misses = Vec::new();
        let mut checks = Vec::new();
        for row in rows {
            let mut node = ContributionNode::decode(&row)?;
            if let Some(version) = row.try_get::<Option<String>, _>("source_version")? {
                let writer = row.try_get("source_writer")?;
                if let Some(hit) = old
                    .entries
                    .get(&node.node_id)
                    .filter(|e| e.version == version && old.scope.allows(&next.scope, writer))
                {
                    if check {
                        checks.push((hit.checked, nodes.len()));
                    }
                    node.proof_lines = Some(hit.lines);
                    next.entries.insert(node.node_id.clone(), hit.clone());
                } else {
                    misses.push((nodes.len(), version));
                }
            }
            nodes.push(node);
        }
        if !checks.is_empty() {
            next.check_oldest(db, &nodes, checks, &mut misses, now)
                .await?;
        }
        for batch in misses.chunks(BATCH) {
            let ids: Vec<_> = batch
                .iter()
                .map(|(i, _)| nodes[*i].node_id.as_str())
                .collect();
            let rows = sqlx::query(BODIES).bind(ids).fetch_all(&mut *db).await?;
            if rows.len() != batch.len() {
                return Err(DataError::Decode(
                    "missing contribution sources in live snapshot".into(),
                ));
            }
            for (row, (i, version)) in rows.into_iter().zip(batch) {
                let node = &mut nodes[*i];
                if row.try_get::<&str, _>("node_id")? != node.node_id {
                    return Err(DataError::Decode(
                        "unexpected contribution source order".into(),
                    ));
                }
                let proof = row.try_get::<Option<&str>, _>("proof")?.unwrap_or_default();
                let helpers = row.try_get::<&str, _>("helpers")?;
                let lines = count_proof_lines(proof) + count_proof_lines(helpers);
                node.proof_lines = Some(lines);
                if next.entries.len() < MAX_CACHED_NODES {
                    let entry = Entry {
                        version: version.clone(),
                        checked: now,
                        fingerprint: fingerprint(proof, helpers),
                        lines,
                    };
                    next.entries.insert(node.node_id.clone(), Arc::new(entry));
                }
            }
        }
        self.replace(next);
        Ok(nodes)
    }
}

impl Snapshot {
    async fn check_oldest(
        &mut self,
        db: &mut PgConnection,
        nodes: &[ContributionNode],
        mut checks: Vec<(Instant, usize)>,
        misses: &mut Vec<(usize, String)>,
        now: Instant,
    ) -> Result<(), DataError> {
        // Only one batch per interval, even after a long idle period. Ordinary
        // hits never advance the individual check times, so the batch rotates.
        if checks.len() > BATCH {
            checks.select_nth_unstable(BATCH);
            checks.truncate(BATCH);
        }
        let ids: Vec<_> = checks
            .iter()
            .map(|(_, i)| nodes[*i].node_id.as_str())
            .collect();
        let rows: HashMap<_, _> = sqlx::query_as::<_, (String, Vec<u8>)>(FINGERPRINTS)
            .bind(ids)
            .fetch_all(db)
            .await?
            .into_iter()
            .collect();
        for (_, i) in checks {
            let id = &nodes[i].node_id;
            let hit = self.entries.get_mut(id).ok_or_else(|| {
                DataError::Decode("missing contribution entry during cache check".into())
            })?;
            if rows
                .get(id)
                .is_some_and(|v| v.as_slice() == hit.fingerprint)
            {
                Arc::make_mut(hit).checked = now;
            } else {
                misses.push((i, hit.version.clone()));
                self.entries.remove(id);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
