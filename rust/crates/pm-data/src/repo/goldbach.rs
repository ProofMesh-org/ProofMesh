//! Read-side projection for the Goldbach submission gateway (#416 A).
//!
//! The wire contract mirrors `proofmesh/goldbach_host.py::gateway_snapshot`
//! and the retired `server.py` admin routes: the submission gateway reads a
//! plan view (eligible lean tasks) and a per-gap detail view with readiness
//! flags. The SQL below is a verbatim port of the production Python queries.

use super::rows::DecodeRow;
use super::{list, optional, PgRepositories};
use crate::DataError;
use async_trait::async_trait;
use sqlx::{postgres::PgRow, Row};

/// One plan-view candidate row.
#[derive(Debug, Clone, PartialEq)]
pub struct GoldbachCandidate {
    pub preflight_passed: bool,
    pub task_id: String,
}

/// One lean task row of the gateway detail view.
#[derive(Debug, Clone, PartialEq)]
pub struct GoldbachTaskSnapshot {
    pub task_id: String,
    pub backend: String,
    pub frozen_statement: String,
    pub shared_prelude: String,
    pub module_name: String,
    pub imports: String,
    /// `tasks.merge_version` is an INTEGER column; the gateway wire contract
    /// carries it as a JSON number (the retired `gateway_snapshot` returned the
    /// raw column value).
    pub merge_version: i32,
    pub status: String,
    pub dispatch_enabled: bool,
    pub tags: String,
    pub root: String,
    pub progress: bool,
    pub certificate_ready: bool,
    pub source: Option<String>,
}

impl GoldbachTaskSnapshot {
    /// A successful preflight alone cannot release source for KProof.
    pub fn source_for_format(&self, format: &str, certificates_enabled: bool) -> Option<&str> {
        if format == "kproof" && !(certificates_enabled && self.certificate_ready) {
            return None;
        }
        self.source.as_deref()
    }
}

#[async_trait]
pub trait GoldbachReadRepository: Send + Sync {
    /// Plan-view candidate task ids: lean `L-*` tasks with a decomposed or
    /// verified root node, merged sources first, then by id.
    async fn goldbach_candidates(&self) -> Result<Vec<GoldbachCandidate>, DataError>;

    /// Detail-view row for one task, or `None` when the task is unknown.
    async fn goldbach_task_snapshot(
        &self,
        task_id: &str,
    ) -> Result<Option<GoldbachTaskSnapshot>, DataError>;
}

const CANDIDATES: &str = "SELECT t.task_id, (t.status='PREFLIGHT_PASSED' AND t.merged_source IS NOT NULL)
                    AS preflight_passed FROM tasks t JOIN nodes n USING(task_id)
                    WHERE t.backend='lean' AND t.task_id LIKE 'L-%' AND n.status IN ('DECOMPOSED','VERIFIED')
                    GROUP BY t.task_id ORDER BY (t.merged_source IS NOT NULL) DESC,t.task_id";

const SNAPSHOT: &str = "WITH snapshot AS MATERIALIZED (
                SELECT t.task_id,t.backend,t.frozen_statement,t.shared_prelude,t.module_name,t.imports,
                    t.merge_version,t.status,t.dispatch_enabled,t.tags,t.merged_source,n.node_id AS root,
                    EXISTS(SELECT 1 FROM nodes p WHERE p.task_id=t.task_id
                           AND p.status IN ('DECOMPOSED','VERIFIED') AND
                           (SELECT v.backend='lean' AND v.compiler_checked!=0 AND v.guard_ok!=0 AND v.ok!=0 FROM verifications v
                            WHERE v.node_id=p.node_id AND v.tier='L1' ORDER BY v.run_id DESC LIMIT 1)) AS progress,
                    FALSE AS certificate_ready,
                    (t.status='PREFLIGHT_PASSED' AND
                       (SELECT ((v.backend='docker' AND v.tier='L2') OR (v.backend='lean' AND v.tier='FULL')) AND v.compiler_checked!=0 AND v.guard_ok!=0 AND v.ok!=0 FROM verifications v
                        WHERE v.node_id=n.node_id AND v.tier IN ('L2','FULL') ORDER BY v.run_id DESC LIMIT 1)) AS preflight_ready
                FROM tasks t JOIN nodes n ON n.task_id=t.task_id AND n.parent_node_id IS NULL
                WHERE t.task_id=$1
            )
            SELECT task_id,backend,frozen_statement,shared_prelude,module_name,imports,merge_version,
                status,dispatch_enabled,tags,root,progress,certificate_ready,
                CASE WHEN backend='lean' AND (preflight_ready OR certificate_ready) THEN merged_source END AS source
            FROM snapshot";

impl DecodeRow for GoldbachCandidate {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            task_id: row.try_get("task_id")?,
            preflight_passed: row.try_get("preflight_passed")?,
        })
    }
}

impl DecodeRow for GoldbachTaskSnapshot {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            task_id: row.try_get("task_id")?,
            backend: row.try_get("backend")?,
            frozen_statement: row.try_get("frozen_statement")?,
            shared_prelude: row.try_get("shared_prelude")?,
            module_name: row.try_get("module_name")?,
            imports: row.try_get("imports")?,
            merge_version: row.try_get("merge_version")?,
            status: row.try_get("status")?,
            dispatch_enabled: row.try_get::<i32, _>("dispatch_enabled")? != 0,
            tags: row.try_get("tags")?,
            root: row.try_get("root")?,
            progress: row.try_get::<bool, _>("progress")?,
            certificate_ready: row.try_get::<bool, _>("certificate_ready")?,
            source: row.try_get("source")?,
        })
    }
}

#[async_trait]
impl GoldbachReadRepository for PgRepositories {
    async fn goldbach_candidates(&self) -> Result<Vec<GoldbachCandidate>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = list(&mut tx, sqlx::query(CANDIDATES)).await?;
        tx.commit().await?;
        Ok(value)
    }

    async fn goldbach_task_snapshot(
        &self,
        task_id: &str,
    ) -> Result<Option<GoldbachTaskSnapshot>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = optional(&mut tx, sqlx::query(SNAPSHOT).bind(task_id)).await?;
        tx.commit().await?;
        Ok(value)
    }
}

/// One credits aggregation row of `GET /api/tasks/<id>/credits`.
///
/// Verbatim port of the retired `service.py::get_task_credits` GROUP BY: every
/// signed VERIFIED/DECOMPOSED node counts once, grouped by member identity.
#[derive(Debug, Clone, PartialEq)]
pub struct GoldbachCreditRow {
    pub contributor: String,
    pub model_id: String,
    pub model_family: String,
    pub harness: String,
    pub harness_version: Option<String>,
    pub verified_leaves: i64,
    pub decompositions: i64,
}

/// Read-side evidence surface of the Goldbach submission gateway (#416 A):
/// credits aggregation consumed by `GET /api/tasks/<id>/credits`.
/// (The built-in certificate queue and `verifier_modules` were retired in
/// migration 0026; dead certificate stubs removed in `BLIND-J1B-03`.)
#[async_trait]
pub trait GoldbachEvidenceRepository: Send + Sync {
    /// Credits aggregation rows for one task (empty result when uncredited).
    async fn goldbach_credit_rows(
        &self,
        task_id: &str,
    ) -> Result<Vec<GoldbachCreditRow>, DataError>;

    /// True when the tasks table holds the id (the retired `required()` 404 gate).
    async fn goldbach_task_exists(&self, task_id: &str) -> Result<bool, DataError>;
}

const CREDIT_ROWS: &str =
    "SELECT contributor,model_id,COALESCE(model_family,'unknown') AS model_family,
                                   COALESCE(harness,'unknown') AS harness,harness_version,
                                   COUNT(*) FILTER (WHERE status='VERIFIED') AS verified_leaves,
                                   COUNT(*) FILTER (WHERE status='DECOMPOSED') AS decompositions
                           FROM nodes WHERE task_id=$1 AND status IN ('VERIFIED','DECOMPOSED')
                           AND contributor IS NOT NULL
                           GROUP BY contributor,model_id,COALESCE(model_family,'unknown'),
                                    COALESCE(harness,'unknown'),harness_version
                           ORDER BY contributor,model_id,model_family,harness,harness_version";

const TASK_EXISTS: &str = "SELECT 1 FROM tasks WHERE task_id=$1";

impl DecodeRow for GoldbachCreditRow {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            contributor: row.try_get("contributor")?,
            model_id: row.try_get("model_id")?,
            model_family: row.try_get("model_family")?,
            harness: row.try_get("harness")?,
            harness_version: row.try_get("harness_version")?,
            verified_leaves: row.try_get("verified_leaves")?,
            decompositions: row.try_get("decompositions")?,
        })
    }
}

#[async_trait]
impl GoldbachEvidenceRepository for PgRepositories {
    async fn goldbach_credit_rows(
        &self,
        task_id: &str,
    ) -> Result<Vec<GoldbachCreditRow>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = list(&mut tx, sqlx::query(CREDIT_ROWS).bind(task_id)).await?;
        tx.commit().await?;
        Ok(value)
    }

    async fn goldbach_task_exists(&self, task_id: &str) -> Result<bool, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = sqlx::query(TASK_EXISTS)
            .bind(task_id)
            .fetch_optional(&mut *tx)
            .await?
            .is_some();
        tx.commit().await?;
        Ok(value)
    }
}
