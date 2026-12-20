//! Project-scoped generic knowledge entries. No bench-specific columns or
//! query paths: research benches submit and search the same resource.
use super::list::page;
use super::{conflict, DbResult};
use pm_domain::projects::{NewKnowledgeEntry, ProjectPage};
use serde_json::{json, Value};
use sqlx::PgConnection;

pub(super) async fn list(
    db: &mut PgConnection,
    project: &str,
    query: &ProjectPage,
    kind: Option<&str>,
    tag: Option<&str>,
    search: Option<&str>,
) -> DbResult<Value> {
    let rows = sqlx::query_scalar(
        "SELECT jsonb_build_object(
             'project_id',project_id,'entry_id',entry_id,'kind',kind,'title',title,
             'tags',to_jsonb(tags),'metadata',metadata,'created_by',created_by,
             'created_at',created_at,'content_preview',left(content,512))
         FROM pm_knowledge_entries
         WHERE project_id=$1
           AND ($2::text IS NULL OR entry_id>$2)
           AND ($3::text IS NULL OR kind=$3)
           AND ($4::text IS NULL OR $4::text=ANY(tags))
           AND ($5::text IS NULL OR search_vector @@ websearch_to_tsquery('simple',$5)
                OR strpos(lower(title),lower($5))>0
                OR strpos(lower(content),lower($5))>0
                OR EXISTS (SELECT 1 FROM unnest(tags) AS tag
                           WHERE strpos(lower(tag),lower($5))>0))
         ORDER BY entry_id LIMIT $6",
    )
    .bind(project)
    .bind(query.after())
    .bind(kind)
    .bind(tag)
    .bind(search)
    .bind(i64::from(query.limit()) + 1)
    .fetch_all(db)
    .await?;
    Ok(page(rows, query.limit(), "entry_id"))
}

pub(super) async fn get(db: &mut PgConnection, project: &str, entry: &str) -> DbResult<Value> {
    let result: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object(
             'project_id',project_id,'entry_id',entry_id,'kind',kind,'title',title,
             'content',content,'tags',to_jsonb(tags),'metadata',metadata,
             'created_by',created_by,'created_at',created_at)
         FROM pm_knowledge_entries WHERE project_id=$1 AND entry_id=$2",
    )
    .bind(project)
    .bind(entry)
    .fetch_one(db)
    .await?;
    Ok(result)
}

pub(super) async fn record(
    db: &mut PgConnection,
    project: &str,
    actor: &str,
    entry: &NewKnowledgeEntry,
) -> DbResult<Value> {
    let receipt = json!({
        "project_id": project,
        "entry_id": entry.entry_id,
        "kind": entry.kind,
        "title": entry.title,
        "tags": entry.tags,
        "metadata": entry.metadata,
        "created_by": actor,
    });
    let inserted = sqlx::query(
        "INSERT INTO pm_knowledge_entries
            (project_id,entry_id,kind,title,content,tags,metadata,created_by)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING",
    )
    .bind(project)
    .bind(&entry.entry_id)
    .bind(&entry.kind)
    .bind(&entry.title)
    .bind(&entry.content)
    .bind(&entry.tags)
    .bind(&entry.metadata)
    .bind(actor)
    .execute(&mut *db)
    .await?;
    if inserted.rows_affected() == 1 {
        return Ok(receipt);
    }
    let same: Option<bool> = sqlx::query_scalar(
        "SELECT created_by=$3 AND kind=$4 AND title=$5 AND content=$6
                AND tags=$7 AND metadata=$8
         FROM pm_knowledge_entries WHERE project_id=$1 AND entry_id=$2",
    )
    .bind(project)
    .bind(&entry.entry_id)
    .bind(actor)
    .bind(&entry.kind)
    .bind(&entry.title)
    .bind(&entry.content)
    .bind(&entry.tags)
    .bind(&entry.metadata)
    .fetch_optional(&mut *db)
    .await?;
    if same == Some(true) {
        Ok(receipt)
    } else {
        Err(conflict("knowledge_entry_conflict"))
    }
}
