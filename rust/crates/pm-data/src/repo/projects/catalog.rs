use super::{conflict, missing, DbResult};
use pm_domain::projects::Binding;
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};

pub(super) async fn inspect(db: &mut PgConnection, p: &str) -> DbResult<Value> {
    let row = sqlx::query("SELECT owner_id,title,visibility FROM pm_projects WHERE project_id=$1")
        .bind(p)
        .fetch_one(&mut *db)
        .await?;
    let benches: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('bench_id',b.bench_id,'enabled',b.enabled,
            'revision',b.revision,'manifest_version',b.manifest_version,'manifest',m.manifest)
         FROM pm_project_benches b JOIN pm_bench_manifests m
           ON (m.project_id,m.bench_id,m.version)=(b.project_id,b.bench_id,b.manifest_version)
         WHERE b.project_id=$1 ORDER BY b.bench_id",
    )
    .bind(p)
    .fetch_all(db)
    .await?;
    Ok(json!({
        "project_id": p,
        "title": row.try_get::<String, _>("title")?,
        "owner_id": row.try_get::<String, _>("owner_id")?,
        "visibility": row.try_get::<String, _>("visibility")?,
        "benches": benches,
    }))
}

pub(super) async fn bind(
    db: &mut PgConnection,
    p: &str,
    bench: &str,
    b: &Binding,
) -> DbResult<Value> {
    // Serialize catalog edits (including two initial inserts) only. Work on
    // unrelated bindings doesn't lock this row.
    sqlx::query("SELECT FROM pm_projects WHERE project_id=$1 FOR UPDATE")
        .bind(p)
        .fetch_one(&mut *db)
        .await?;
    let old: Option<(i64, String)> = sqlx::query_as(
        "SELECT revision,manifest_version FROM pm_project_benches
         WHERE project_id=$1 AND bench_id=$2 FOR UPDATE",
    )
    .bind(p)
    .bind(bench)
    .fetch_optional(&mut *db)
    .await?;
    if old.as_ref().map_or(0, |o| o.0) != b.expected_revision {
        return Err(conflict("binding_revision_changed"));
    }
    if old.is_none() {
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pm_project_benches WHERE project_id=$1")
                .bind(p)
                .fetch_one(&mut *db)
                .await?;
        if count >= 32 {
            return Err(conflict("project_bench_limit"));
        }
    }
    let version = if let Some(m) = &b.manifest {
        let manifest = json!(m);
        sqlx::query(
            "INSERT INTO pm_bench_manifests(project_id,bench_id,version,manifest)
            VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING",
        )
        .bind(p)
        .bind(bench)
        .bind(&m.version)
        .bind(&manifest)
        .execute(&mut *db)
        .await?;
        let same: bool = sqlx::query_scalar(
            "SELECT manifest=$4 FROM pm_bench_manifests
            WHERE project_id=$1 AND bench_id=$2 AND version=$3",
        )
        .bind(p)
        .bind(bench)
        .bind(&m.version)
        .bind(&manifest)
        .fetch_one(&mut *db)
        .await?;
        if !same {
            return Err(conflict("manifest_version_immutable"));
        }
        &m.version
    } else {
        &old.as_ref().ok_or_else(missing)?.1
    };
    let revision: i64 = sqlx::query_scalar(
        "INSERT INTO pm_project_benches(project_id,bench_id,manifest_version,enabled,revision)
         VALUES ($1,$2,$3,$4,1) ON CONFLICT (project_id,bench_id) DO UPDATE
            SET manifest_version=EXCLUDED.manifest_version,enabled=EXCLUDED.enabled,
                revision=pm_project_benches.revision+1 RETURNING revision",
    )
    .bind(p)
    .bind(bench)
    .bind(version)
    .bind(b.enabled)
    .fetch_one(db)
    .await?;
    Ok(
        json!({"project_id":p,"bench_id":bench,"revision":revision,"enabled":b.enabled,"manifest_version":version}),
    )
}
