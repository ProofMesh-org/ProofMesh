//! Single-writer recovery for the two legacy gateway settings. No outbound I/O.
use crate::{DataError, PgPoolHandle};
use pm_domain::goldbach_receipt::{reconcile_observation, recover, Observation, Recovery};
use serde_json::Value;
use sqlx::PgConnection;

const JOBS: &str = "goldbach_gateway_jobs";
const OUTBOX: &str = "goldbach_outbox";
fn invalid() -> DataError {
    DataError::Conflict("invalid or mismatched gateway receipt".into())
}
async fn load(db: &mut PgConnection, name: &str, apply: bool) -> Result<Value, DataError> {
    let raw: String = sqlx::query_scalar(if apply {
        "SELECT value FROM runtime_settings WHERE name=$1 FOR UPDATE"
    } else {
        "SELECT value FROM runtime_settings WHERE name=$1"
    })
    .bind(name)
    .fetch_optional(db)
    .await?
    .ok_or_else(invalid)?;
    serde_json::from_str(&raw).map_err(|_| invalid())
}
/// Call only with the legacy gateway stopped. Lock in lexical order, then
/// write the job and reconcile its outbox entry in the same transaction.
pub async fn recover_local(
    pool: &PgPoolHandle,
    key: &str,
    now: f64,
) -> Result<Recovery, DataError> {
    reconcile(pool, key, now, None).await
}

/// Accept observations gathered before taking any database locks. An absent
/// observation never authorizes dispatch and cannot resolve an ambiguous upload.
pub async fn reconcile(
    pool: &PgPoolHandle,
    key: &str,
    now: f64,
    observed: Option<Observation<'_>>,
) -> Result<Recovery, DataError> {
    evaluate(pool, key, now, observed, true).await
}

/// Simulate the identical checks on an immutable snapshot, with no row locks.
pub async fn preview(
    pool: &PgPoolHandle,
    key: &str,
    now: f64,
    observed: Option<Observation<'_>>,
) -> Result<Recovery, DataError> {
    evaluate(pool, key, now, observed, false).await
}

async fn evaluate(
    pool: &PgPoolHandle,
    key: &str,
    now: f64,
    observed: Option<Observation<'_>>,
    apply: bool,
) -> Result<Recovery, DataError> {
    let mut tx = if apply {
        pool.begin_read_write().await?
    } else {
        pool.begin_read_only().await?
    };
    // A configured but unmigrated schema must not fall through to public.
    sqlx::query(
        "SELECT pg_catalog.set_config('search_path',pg_catalog.quote_ident(current_schema()),true)",
    )
    .execute(&mut *tx)
    .await?;
    let mut jobs = load(&mut tx, JOBS, apply).await?;
    let mut outbox = load(&mut tx, OUTBOX, apply).await?;
    let before = jobs.clone();
    let result = match observed {
        None => recover(&mut outbox, &mut jobs, key, now),
        Some(o) => reconcile_observation(&mut outbox, &mut jobs, key, now, o),
    }
    .ok_or_else(invalid)?;
    if apply && result == Recovery::Recorded {
        for (name, doc) in [(JOBS, &jobs), (OUTBOX, &outbox)] {
            if name == JOBS && *doc == before {
                continue;
            }
            if sqlx::query("UPDATE runtime_settings SET value=$2,version=version+1 WHERE name=$1")
                .bind(name)
                .bind(doc.to_string())
                .execute(&mut *tx)
                .await?
                .rows_affected()
                != 1
            {
                return Err(invalid());
            }
        }
    }
    tx.commit().await?;
    Ok(result)
}
