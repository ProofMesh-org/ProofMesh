use super::*;

async fn node(
    db: &mut PgConnection,
    node_id: &str,
    lock: bool,
) -> Result<NodeAttribution, DataError> {
    let suffix = if lock { " FOR UPDATE" } else { "" };
    let row = sqlx::query(&format!(
        "SELECT node_id, task_id, status, difficulty, contributor FROM nodes WHERE node_id = $1{suffix}"
    ))
    .bind(node_id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| DataError::NotFound("node_not_found".into()))?;
    let contributor: Option<String> = row.try_get("contributor")?;
    Ok(NodeAttribution {
        node_id: row.try_get("node_id")?,
        task_id: row.try_get("task_id")?,
        status: row.try_get("status")?,
        difficulty: row.try_get("difficulty")?,
        canonical_member: contributor
            .as_deref()
            .map(|c| canonical_member(c).to_owned()),
        contributor,
    })
}

pub(super) async fn detail(
    repo: &PgRepositories,
    node_id: &str,
) -> Result<AdminNodeDetail, DataError> {
    // A single REPEATABLE READ snapshot keeps the node and the latest change consistent.
    let mut tx = repo.pool.begin_read_only().await?;
    let node = node(&mut tx, node_id, false).await?;
    let rows = sqlx::query(
        "SELECT id, actor, old_contributor, new_contributor, reason, at
         FROM node_contributor_changes WHERE node_id = $1 ORDER BY id DESC LIMIT 10",
    )
    .bind(node_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let history = rows
        .iter()
        .map(|row| {
            Ok(ContributorChange {
                id: row.try_get("id")?,
                actor: row.try_get("actor")?,
                old_contributor: row.try_get("old_contributor")?,
                new_contributor: row.try_get("new_contributor")?,
                reason: row.try_get("reason")?,
                at: row.try_get("at")?,
            })
        })
        .collect::<Result<_, DataError>>()?;
    Ok(AdminNodeDetail { node, history })
}

pub(super) async fn correct(
    repo: &PgRepositories,
    node_id: &str,
    actor: &str,
    input: ContributorCorrection,
) -> Result<ContributorCorrectionResult, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let mut node = node(&mut tx, node_id, true).await?;
    // Decomposed ancestors earn a share of productive verified descendants.
    if !matches!(node.status.as_str(), "VERIFIED" | "DECOMPOSED") {
        return Err(DataError::Conflict("node_not_attributable".into()));
    }
    if input
        .expected_contributor
        .as_ref()
        .is_some_and(|v| v != &node.contributor)
    {
        return Err(DataError::Conflict("contributor_changed".into()));
    }
    let old_contributor = node.contributor.clone();
    let new_contributor = input.contributor;
    let mut audit_id = None;
    if old_contributor.as_deref() != Some(&new_contributor) {
        sqlx::query("UPDATE nodes SET contributor = $2 WHERE node_id = $1")
            .bind(node_id)
            .bind(&new_contributor)
            .execute(&mut *tx)
            .await?;
        audit_id = Some(
            sqlx::query_scalar(
                "INSERT INTO node_contributor_changes
                 (node_id, task_id, actor, old_contributor, new_contributor, reason)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
            )
            .bind(node_id)
            .bind(&node.task_id)
            .bind(actor)
            .bind(&old_contributor)
            .bind(&new_contributor)
            .bind(&input.reason)
            .fetch_one(&mut *tx)
            .await?,
        );
        node.canonical_member = Some(canonical_member(&new_contributor).to_owned());
        node.contributor = Some(new_contributor.clone());
    }
    tx.commit().await?;
    Ok(ContributorCorrectionResult {
        node,
        changed: audit_id.is_some(),
        old_contributor,
        new_contributor,
        audit_id,
    })
}
