//! Bounded local snapshot reads and optional task staging.
use pm_data::PgPoolHandle;
use pm_router::now_seconds;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

/// #726 slice 4: full-snapshot auto import loop.
///
/// Reads the operator-provided read-only main-site `gaps.json` snapshot on
/// each tick, refreshes the discovery health snapshot (the listing carries no
/// `proved` flag: every gap there is open), and — only when the
/// `goldbach_auto_import_enabled` runtime switch is on — stages tasks matching
/// the configured program/track/priority selectors. Platform-neutral: plain
/// file read + database, no trusted CLI.
pub fn spawn_goldbach_auto_import_loop(
    pool: PgPoolHandle,
    gaps_file: std::path::PathBuf,
    revision: Option<String>,
    policy: pm_data::goldbach_sync::autofill::ImportPolicy,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let triggered = tokio::select! {
                _ = shutdown_rx.changed() => false,
                _ = ticker.tick() => true,
            };
            if !triggered || *shutdown_rx.borrow() {
                break;
            }
            let now = now_seconds();
            goldbach_auto_import_once(&pool, &gaps_file, revision.as_deref(), &policy, now).await;
        }
        tracing::info!("background goldbach auto import stopped");
    })
}

/// Size cap for the read-only gaps snapshot (the published file is ~3.3 MiB).
const MAX_GAPS_FILE_BYTES: u64 = 32 * 1024 * 1024;

async fn save_auto_import_state(pool: &PgPoolHandle, state: &serde_json::Value) {
    pm_data::goldbach_sync::autofill::save_auto_import_state(pool, state).await;
}

/// One auto-import tick. Exposed so tests can drive the body directly.
pub async fn goldbach_auto_import_once(
    pool: &PgPoolHandle,
    gaps_file: &std::path::Path,
    revision: Option<&str>,
    policy: &pm_data::goldbach_sync::autofill::ImportPolicy,
    now: f64,
) {
    use pm_data::goldbach_sync::autofill::{
        goldbach_auto_import_enabled, run_goldbach_auto_import,
    };
    // File I/O and JSON parsing run on the blocking pool: the snapshot can be
    // up to 32 MiB and must not stall a Tokio worker thread.
    let path_for_read = gaps_file.to_path_buf();
    let read = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, String> {
        let meta = std::fs::metadata(&path_for_read).map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.len() > MAX_GAPS_FILE_BYTES {
            return Err("gaps snapshot is not a bounded regular file".into());
        }
        let bytes = std::fs::read(&path_for_read).map_err(|e| e.to_string())?;
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())
    })
    .await
    .map_err(|error| format!("gaps snapshot read task failed: {error}"))
    .and_then(|result| result);
    let doc = match read {
        Ok(doc) => doc,
        Err(error) => {
            tracing::warn!(error = %error, "goldbach gaps snapshot read failed");
            save_auto_import_state(
                pool,
                &serde_json::json!({"last_run_at": now, "last_error": error, "created_count": 0}),
            )
            .await;
            return;
        }
    };
    // Validate the snapshot before touching the discovery health table: a
    // truncated/corrupt document ({}) must record an error instead of
    // overwriting `goldbach_sync_health` with open_gaps = 0.
    let Some(raw_rows) = doc["gaps"].as_array() else {
        let error = "gaps snapshot has no `gaps` array";
        tracing::warn!(error, "goldbach gaps snapshot invalid");
        save_auto_import_state(
            pool,
            &serde_json::json!({"last_run_at": now, "last_error": error, "created_count": 0}),
        )
        .await;
        return;
    };
    // Refresh the discovery health snapshot from the same document, keeping
    // each row's own `proved` flag.
    let rows: Vec<serde_json::Value> = raw_rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "id": row["id"],
                "proved": row["proved"].as_bool().unwrap_or(false),
            })
        })
        .collect();
    let synth = serde_json::json!({"catalogue_revision": revision, "gaps": rows});
    if let Err(error) =
        pm_data::goldbach_sync::scan::run_goldbach_sync_scan(pool, &synth, now, &[]).await
    {
        tracing::warn!(error = %error, "goldbach gaps snapshot health refresh failed");
    }
    let enabled = goldbach_auto_import_enabled(pool).await.unwrap_or(false);
    if !enabled {
        save_auto_import_state(
            pool,
            &serde_json::json!({"last_run_at": now, "enabled": false, "created_count": 0, "last_error": null}),
        )
        .await;
        return;
    }
    match run_goldbach_auto_import(pool, &doc, now, policy).await {
        Ok(report) => {
            tracing::info!(
                created = report.created.len(),
                eligible = report.eligible,
                capped = report.capped,
                "goldbach auto import pass completed"
            );
            save_auto_import_state(
                pool,
                &serde_json::json!({
                    "last_run_at": now, "enabled": true, "last_error": null,
                    "created_count": report.created.len(), "created": report.created,
                    "eligible": report.eligible, "skipped_existing": report.skipped_existing,
                    "skipped_invalid": report.skipped_invalid, "capped": report.capped,
                }),
            )
            .await;
        }
        Err(error) => {
            tracing::warn!(error = %error, "goldbach auto import pass failed");
            save_auto_import_state(
                pool,
                &serde_json::json!({"last_run_at": now, "enabled": true, "created_count": 0, "last_error": error.to_string()}),
            )
            .await;
        }
    }
}
