use super::*;
use sqlx::Row;

const MAX_CACHED_NODES: usize = 32_768;
const BATCH: usize = 64;

// Only the two source fields selected by the contribution scorer can affect the
// count. An in-place correction may have the same byte length and node version.
const METADATA: &str = "
SELECT node_id, parent_node_id, version, status, difficulty, contributor,
       model_id, harness, statement,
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

impl LiveCache {
    pub(in crate::repo) async fn nodes(
        &self,
        db: &mut PgConnection,
    ) -> Result<Vec<ContributionNode>, DataError> {
        let rows = sqlx::query(METADATA).fetch_all(&mut *db).await?;
        let old = current(&self.lines);
        let mut next = Snapshot::new();
        let mut nodes = Vec::with_capacity(rows.len());
        let mut misses = Vec::new();
        for row in rows {
            let mut node = ContributionNode::decode(&row)?;
            if let Some(version) = row.try_get::<Option<String>, _>("source_version")? {
                if let Some(hit) = old.get(&node.node_id).filter(|e| e.matches(&version)) {
                    node.proof_lines = Some(hit.value);
                    next.insert(node.node_id.clone(), hit.clone());
                } else {
                    misses.push((nodes.len(), version));
                }
            }
            nodes.push(node);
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
                if next.len() < MAX_CACHED_NODES {
                    next.insert(node.node_id.clone(), Entry::new(version.clone(), lines));
                }
            }
        }
        replace(&self.lines, next);
        Ok(nodes)
    }
}
