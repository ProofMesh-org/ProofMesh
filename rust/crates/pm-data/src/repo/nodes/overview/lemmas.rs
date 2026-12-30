use super::decode_json_vec;
use crate::{DataError, PgRepositories};
use pm_domain::{SearchVerifiedLemmasQuery, VerifiedLemmaRecord};
use sqlx::Row;

fn escape_like_pattern(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

pub(in crate::repo::nodes) async fn search_verified_lemmas(
    repo: &PgRepositories,
    query: &SearchVerifiedLemmasQuery,
) -> Result<Vec<VerifiedLemmaRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let token_patterns: Vec<String> = query
        .tokens
        .iter()
        .map(|tok| escape_like_pattern(tok))
        .collect();
    let rows = sqlx::query(
        "SELECT n.task_id, t.module_name, t.status AS task_status, t.tags,
                n.node_id, (n.parent_node_id IS NULL) AS is_root,
                n.statement, n.imports, n.contributor,
                CASE WHEN $5::boolean THEN COALESCE(n.verified_body, '') ELSE '' END AS verified_body
         FROM nodes n
         JOIN tasks t ON t.task_id = n.task_id
         WHERE n.status = 'VERIFIED'
           AND t.status <> 'ARCHIVED'
           AND ($1::text IS NULL OR n.task_id = $1)
           AND ($2::boolean = FALSE OR t.status IN ('MERGED', 'GOLDBACH_PROVED'))
           AND ($4::text IS NULL OR EXISTS (
               SELECT 1 FROM jsonb_array_elements_text(
                   CASE WHEN jsonb_typeof(pm_json_extract_jsonb(t.tags, '$')) = 'array'
                        THEN pm_json_extract_jsonb(t.tags, '$')
                        ELSE '[]'::jsonb END
               ) AS tag(value)
               WHERE lower(tag.value) = lower($4)
           ))
           AND NOT EXISTS (
               SELECT 1 FROM unnest($3::text[]) AS tok
               WHERE NOT (
                   n.statement ILIKE tok ESCAPE '\\'
                   OR n.node_id ILIKE tok ESCAPE '\\'
                   OR n.task_id ILIKE tok ESCAPE '\\'
                   OR t.module_name ILIKE tok ESCAPE '\\'
                   OR t.tags ILIKE tok ESCAPE '\\'
               )
           )
         ORDER BY
           (EXISTS (
               SELECT 1 FROM jsonb_array_elements_text(
                   CASE WHEN jsonb_typeof(pm_json_extract_jsonb(t.tags, '$')) = 'array'
                        THEN pm_json_extract_jsonb(t.tags, '$')
                        ELSE '[]'::jsonb END
               ) AS tag(value)
               WHERE lower(tag.value) = 'tool-kit'
           )) DESC,
           (t.status IN ('MERGED', 'GOLDBACH_PROVED')) DESC,
           (n.parent_node_id IS NULL) DESC,
           n.task_id ASC,
           n.seq ASC
         LIMIT $6",
    )
    .bind(query.task_id.as_deref())
    .bind(query.only_merged)
    .bind(&token_patterns)
    .bind(query.tag.as_deref())
    .bind(query.include_proof)
    .bind(query.candidate_limit.clamp(1, 500))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let tags_raw: String = row.try_get("tags")?;
        let imports_raw: String = row.try_get("imports")?;
        items.push(VerifiedLemmaRecord {
            task_id: row.try_get("task_id")?,
            module_name: row.try_get("module_name")?,
            task_status: row.try_get("task_status")?,
            tags: decode_json_vec(&tags_raw)?,
            node_id: row.try_get("node_id")?,
            is_root: row.try_get("is_root")?,
            statement: row.try_get("statement")?,
            imports: decode_json_vec(&imports_raw)?,
            contributor: row.try_get("contributor")?,
            verified_body: row.try_get("verified_body")?,
        });
    }
    Ok(items)
}
