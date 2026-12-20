//! Stage explicitly selected missing gaps from a Host scan. Only the public
//! contract is persisted. Lease acquisition and admission belong to the caller.
use super::Checkpoint;
use crate::{DataError, PgPoolHandle};
use pm_domain::{
    goldbach_gap::{public_gap, PublicGap},
    goldbach_sync::Source,
    is_goldbach_gap_id, validate_import_module,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use std::collections::BTreeSet;

/// Transient status fields from a caller-authenticated observation.
/// Never pass credentials or raw lease documents to the importer.
#[derive(Clone, Copy)]
pub struct LeaseMetadata<'a> {
    pub authenticated: bool,
    pub gap: &'a str,
    pub problem: &'a str,
    pub kind: &'a str,
    pub state: &'a str,
}

pub struct Plan {
    gaps: Vec<PublicGap>,
}

fn invalid() -> DataError {
    DataError::Conflict("invalid or inconsistent Goldbach import selection".into())
}

impl Plan {
    /// Require one public contract and working lease for each independently
    /// selected ID. No raw catalogue entries or automatic selection.
    pub fn new(
        selected: &[String],
        entries: Vec<(PublicGap, LeaseMetadata<'_>)>,
    ) -> Result<Self, DataError> {
        let mut remaining: BTreeSet<_> = selected.iter().map(String::as_str).collect();
        if selected.is_empty()
            || remaining.len() != selected.len()
            || entries.len() != selected.len()
        {
            return Err(invalid());
        }
        let mut gaps = Vec::with_capacity(entries.len());
        for (gap, lease) in entries {
            let id = gap.task_id.as_str();
            if !remaining.remove(id)
                || id.len() > 200
                || !is_goldbach_gap_id(id)
                || !lease.authenticated
                || lease.gap != id
                || lease.problem != "goldbach"
                || lease.kind != "prove"
                || lease.state != "working"
            {
                return Err(invalid());
            }
            // PublicGap fields are mutable. Recheck the canonical projection
            // so a hand-built or edited value cannot bypass the parser.
            let checked = public_gap(&json!({
                "id": id, "module": gap.module_name,
                "statement": gap.frozen_statement, "imports": gap.imports,
            }))
            .map_err(|_| invalid())?;
            if gap != checked
                || gap
                    .imports
                    .iter()
                    .any(|name| name == &gap.module_name || validate_import_module(name).is_err())
            {
                return Err(invalid());
            }
            gaps.push(gap);
        }
        gaps.sort_unstable_by(|a, b| a.task_id.cmp(&b.task_id));
        Ok(Self { gaps })
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.gaps.iter().map(|gap| gap.task_id.as_str())
    }

    /// Consume the Host checkpoint taken before selection. A conflict drops
    /// the entire transaction, including earlier roots and creation notes.
    pub async fn apply(
        self,
        pool: &PgPoolHandle,
        checkpoint: Checkpoint,
        now: f64,
    ) -> Result<Checkpoint, DataError> {
        if checkpoint.source != Source::Host
            || !now.is_finite()
            || now < checkpoint.progress().retry_after
            || now < checkpoint.progress().last_full_sync_at
        {
            return Err(invalid());
        }
        let mut tx = pool.begin_read_write().await?;
        // Use the scheduler's schema lock and avoid falling through to public.
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtext(current_schema())),
                    pg_catalog.set_config('search_path',pg_catalog.quote_ident(current_schema()),true)",
        )
        .execute(&mut *tx)
        .await?;
        let mut created = 0;
        for gap in &self.gaps {
            if stage(&mut tx, gap, now).await? {
                created += 1;
            }
        }
        if created == 0 {
            // Replaying matching tasks must not consume another full sync.
            let current = Checkpoint::load(&mut tx, Source::Host).await?;
            if current.version() != checkpoint.version() {
                return Err(DataError::Conflict("sync checkpoint changed".into()));
            }
            tx.commit().await?;
            return Ok(current);
        }
        // A selected subset invalidates competing scans but does not prove a
        // complete catalogue scan. Preserve both tier clocks and all counters.
        let progress = checkpoint.progress.clone();
        checkpoint.commit_progress(tx, progress).await
    }
}

pub(super) async fn stage(
    db: &mut PgConnection,
    gap: &PublicGap,
    now: f64,
) -> Result<bool, DataError> {
    let inserted = sqlx::query(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,allowed_imports,
                              backend,status,dispatch_enabled,tags)
           VALUES($1,$2,$3,to_jsonb($4::text[])::text,to_jsonb($4::text[])::text,
                  'lean','GOLDBACH_STANDBY',0,'["goldbach-fallback"]')
           ON CONFLICT(task_id) DO NOTHING"#,
    )
    .bind(&gap.task_id)
    .bind(&gap.module_name)
    .bind(&gap.frozen_statement)
    .bind(&gap.imports)
    .execute(&mut *db)
    .await?;
    if inserted.rows_affected() == 0 {
        check_existing(db, gap).await?;
        return Ok(false);
    }

    // Bounded ASCII identifier even for the longest catalogue slug.
    let root = format!("root_{:x}", Sha256::digest(gap.task_id.as_bytes()));
    sqlx::query(
        "INSERT INTO nodes(node_id,task_id,statement,imports,status)
         VALUES($1,$2,$3,to_jsonb($4::text[])::text,'OPEN')",
    )
    .bind(&root)
    .bind(&gap.task_id)
    .bind(&gap.frozen_statement)
    .bind(&gap.imports)
    .execute(&mut *db)
    .await?;
    crate::summary_changes::touch_node_summary_change(db, &root, &gap.task_id).await?;
    sqlx::query(
        "INSERT INTO task_notes(task_id,author_member,author_role,authority,kind,content,created_at)
         VALUES($1,'goldbach-gateway:auto','host','authoritative','goldbach_created',
                'Imported from Goldbach. Awaiting admission.',$2)",
    )
    .bind(&gap.task_id)
    .bind(now)
    .execute(db)
    .await?;
    Ok(true)
}

// Lock the task before its roots. Compare JSON structurally. A matching task
// may have progressed since import, so leave its policy and work untouched.
async fn check_existing(db: &mut PgConnection, gap: &PublicGap) -> Result<(), DataError> {
    let task = sqlx::query(
        "SELECT task_id FROM tasks WHERE task_id=$1 AND module_name=$2 AND frozen_statement=$3
           AND backend='lean' AND shared_prelude=''
           AND pm_json_extract_jsonb(imports,'$')=to_jsonb($4::text[])
           AND pm_json_extract_jsonb(allowed_imports,'$')=to_jsonb($4::text[])
           AND pm_json_extract_jsonb(overlay_pins,'$')='{}'::jsonb
           AND pm_json_extract_jsonb(trusted_module_versions,'$')='{}'::jsonb
         FOR UPDATE",
    )
    .bind(&gap.task_id)
    .bind(&gap.module_name)
    .bind(&gap.frozen_statement)
    .bind(&gap.imports)
    .fetch_optional(&mut *db)
    .await?;
    if task.is_none() {
        return Err(DataError::Conflict("frozen Goldbach task changed".into()));
    }

    let roots: Vec<bool> = sqlx::query_scalar(
        "SELECT (statement=$2 AND pm_json_extract_jsonb(imports,'$')=to_jsonb($3::text[])
                 AND pm_json_extract_jsonb(depends_on,'$')='[]'::jsonb) IS TRUE
         FROM nodes WHERE task_id=$1 AND parent_node_id IS NULL
         ORDER BY node_id LIMIT 2 FOR UPDATE",
    )
    .bind(&gap.task_id)
    .bind(&gap.frozen_statement)
    .bind(&gap.imports)
    .fetch_all(db)
    .await?;
    if roots != [true] {
        return Err(DataError::Conflict(
            "missing or conflicting Goldbach root".into(),
        ));
    }
    Ok(())
}
