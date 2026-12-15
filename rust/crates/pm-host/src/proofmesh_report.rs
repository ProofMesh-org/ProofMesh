//! #507 transport: report staged problem passes to the ProofMesh receiver.
//!
//! Reads the staging snapshot, builds the distributions payload for every
//! reportable item (capture carried the contract fields), signs it with the
//! per-member secret (env `PROOFMESH_REPORT_SECRET`, never stored in the
//! database), POSTs to the configured receiver and applies the verdict
//! through `pm_data::goldbach_report::apply_report_result`. Gated by the
//! `goldbach_report_enabled` switch (default off) plus the receiver URL and
//! signer uid settings; missing contract fields keep an item out of the queue
//! (never invented), and repeated `pending` verdicts burn at most
//! [`MAX_REPORT_ATTEMPTS`] attempts before the item is marked stuck.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pm_data::goldbach_report::{
    apply_report_result, build_distribution_payload, parse_report_response, receiver_url,
    report_enabled, sign_headers, signer_uid, ApplyOutcome, BatchIdentity, ReportOutcome, Roster,
    DISTRIBUTIONS_PATH,
};
use pm_data::problem_pass::{
    cluster_roster, load_staging_snapshot, reportable, save_staging_cas,
    with_session_advisory_lock, StagedProblemPass,
};
use pm_data::{DataError, PgPoolHandle, PgRepositories, ScoreLedgerRepository};
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

pub const SECRET_ENV: &str = "PROOFMESH_REPORT_SECRET";
pub const MAX_REPORT_ATTEMPTS: u32 = 10;
/// Session advisory-lock key serializing concurrent report ticks across
/// hosts (see [`with_session_advisory_lock`]).
const TICK_LOCK_KEY: i64 = 507_001;
/// Hard cap on the receiver response body (#540 responses are small JSON).
pub const MAX_RESPONSE_BYTES: u64 = 64 * 1024;

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs_f64())
        .unwrap_or_default()
}

fn identity_for(item: &StagedProblemPass) -> Option<BatchIdentity> {
    Some(BatchIdentity {
        desk: item.desk.clone()?,
        gap: item.gap.clone()?,
        submission_id: item.receipt_key.clone(),
        run_id: item.run_id?,
        version: item.version?,
    })
}

/// HTTPS-only per contract; loopback plaintext stays allowed for local
/// receivers and tests, so a misconfigured scheme cannot leak signed batches
/// over plaintext.
fn receiver_url_allowed(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return false;
    };
    match url.scheme() {
        "https" => true,
        "http" => {
            matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "::1"))
                || url.host_str().is_some_and(|host| host.starts_with("127."))
        }
        _ => false,
    }
}

/// Reads the response body with a hard byte cap; a receiver streaming more
/// than [`MAX_RESPONSE_BYTES`] is treated as malformed, not buffered whole.
async fn read_body_capped(mut response: reqwest::Response) -> Result<Vec<u8>, DataError> {
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| DataError::Decode(err.to_string()))?
    {
        buf.extend_from_slice(&chunk);
        if buf.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(DataError::Decode(format!(
                "receiver response exceeds {MAX_RESPONSE_BYTES} bytes"
            )));
        }
    }
    Ok(buf)
}

/// One transport tick: advance every reportable staging item against the
/// receiver. Returns how many items changed state (reported, retried or
/// marked stuck). Concurrent ticks serialize on a session advisory lock; a
/// tick that cannot take it, or whose staging CAS loses, defers to the next
/// tick (ledger writes stay idempotent on the shared settle key).
pub async fn report_tick(
    pool: &PgPoolHandle,
    ledger: &dyn ScoreLedgerRepository,
    client: &reqwest::Client,
    base_url: &str,
    secret: &[u8],
    signer: u64,
    now: f64,
) -> Result<usize, DataError> {
    if !report_enabled(pool).await? {
        return Ok(0);
    }
    if !receiver_url_allowed(base_url) {
        tracing::warn!(
            target: "proofmesh.report",
            base_url,
            "receiver URL scheme refused (https required outside loopback)"
        );
        return Ok(0);
    }
    match with_session_advisory_lock(pool, TICK_LOCK_KEY, || {
        report_tick_inner(pool, ledger, client, base_url, secret, signer, now)
    })
    .await?
    {
        Some(advanced) => Ok(advanced),
        None => Ok(0),
    }
}

async fn report_tick_inner(
    pool: &PgPoolHandle,
    ledger: &dyn ScoreLedgerRepository,
    client: &reqwest::Client,
    base_url: &str,
    secret: &[u8],
    signer: u64,
    now: f64,
) -> Result<usize, DataError> {
    let mut snapshot = load_staging_snapshot(pool).await?;
    let mut member_ids: Vec<String> = snapshot
        .doc
        .items
        .iter()
        .filter(|item| reportable(item))
        .flat_map(|item| item.ratio_vector.keys().cloned())
        .collect();
    member_ids.sort();
    member_ids.dedup();
    if member_ids.is_empty() {
        return Ok(0);
    }
    let roster: Roster = cluster_roster(pool, &member_ids).await?;
    let mut advanced = 0usize;
    for item in snapshot.doc.items.iter_mut() {
        if !reportable(item) {
            continue;
        }
        if item.report_attempts >= MAX_REPORT_ATTEMPTS {
            item.report_stuck = true;
            advanced += 1;
            continue;
        }
        let Some(identity) = identity_for(item) else {
            continue;
        };
        let payload = build_distribution_payload(
            &identity,
            item.total_points.unwrap_or_default(),
            &item.ratio_vector,
            &roster,
        );
        if payload.members.is_empty() {
            // Nothing splittable against the known roster: keep staged, do not
            // burn attempts on an empty batch.
            continue;
        }
        let body =
            serde_json::to_string(&payload).map_err(|err| DataError::Decode(err.to_string()))?;
        let (time_header, signature) = sign_headers(
            secret,
            "POST",
            DISTRIBUTIONS_PATH,
            now.max(0.) as u64,
            &body,
        );
        let response = client
            .post(format!("{base_url}{}", DISTRIBUTIONS_PATH))
            .header("X-PM-Uid", signer.to_string())
            .header("X-PM-Time", time_header)
            .header("X-PM-Signature", signature)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|err| DataError::Query(err.to_string()))?;
        if !response.status().is_success()
            || response
                .content_length()
                .is_some_and(|len| len > MAX_RESPONSE_BYTES)
        {
            item.report_attempts += 1;
            advanced += 1;
            continue;
        }
        let body = match read_body_capped(response).await {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(target: "proofmesh.report", %err, "receiver body rejected");
                item.report_attempts += 1;
                advanced += 1;
                continue;
            }
        };
        let text = String::from_utf8(body).map_err(|err| DataError::Decode(err.to_string()))?;
        let json: Value =
            serde_json::from_str(&text).map_err(|err| DataError::Decode(err.to_string()))?;
        let outcome = parse_report_response(&json)?;
        match outcome {
            ReportOutcome::Posted { .. } | ReportOutcome::NoCredit => {
                let applied = apply_report_result(
                    pool,
                    ledger,
                    &identity.desk,
                    &identity.submission_id,
                    &outcome,
                    &roster,
                    now,
                )
                .await?;
                if applied == ApplyOutcome::Applied {
                    item.reported = true;
                    advanced += 1;
                } else {
                    // A gate (e.g. the ledger switch) refused the verdict:
                    // leave the batch unreported so a later tick retries once
                    // re-enabled, instead of losing it silently.
                    tracing::warn!(
                        target: "proofmesh.report",
                        receipt_key = %item.receipt_key,
                        "report verdict not applied; batch kept for retry"
                    );
                }
            }
            ReportOutcome::Pending => {
                item.report_attempts += 1;
                advanced += 1;
            }
        }
    }
    // apply_report_result drains staging per posted verdict mid-tick and
    // bumps the row version, so the snapshot loaded at tick start is stale
    // by save time. Reload and merge the tick's transport-state fields
    // (only the tick writes them; confirmed/captured state belongs to the
    // fresh document) before the CAS save.
    let mut fresh = load_staging_snapshot(pool).await?;
    for fresh_item in fresh.doc.items.iter_mut() {
        if let Some(tick_item) = snapshot
            .doc
            .items
            .iter()
            .find(|item| item.receipt_key == fresh_item.receipt_key)
        {
            fresh_item.reported = tick_item.reported;
            fresh_item.report_attempts = tick_item.report_attempts;
            fresh_item.report_stuck = tick_item.report_stuck;
        }
    }
    if !save_staging_cas(pool, &fresh.doc, fresh.version).await? {
        // A concurrent writer moved the staging version: drop this tick's
        // staging mutations. Ledger writes are idempotent on the shared
        // settle key and the next tick retries, so nothing is lost.
        tracing::warn!(
            target: "proofmesh.report",
            "staging CAS conflict; tick state deferred to next tick"
        );
    }
    Ok(advanced)
}

/// Background loop: gated by `goldbach_report_enabled`; skips ticks while the
/// receiver URL / signer uid / secret are not configured.
pub fn spawn_proofmesh_report_loop(
    pool: PgPoolHandle,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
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
            if !report_enabled(&pool).await.unwrap_or(false) {
                continue;
            }
            let (Some(url), Some(signer)) = (
                receiver_url(&pool).await.unwrap_or(None),
                signer_uid(&pool).await.unwrap_or(None),
            ) else {
                continue;
            };
            let Some(secret) =
                std::env::var_os(SECRET_ENV).map(|value| value.to_string_lossy().into_owned())
            else {
                continue;
            };
            let ledger = PgRepositories::new(pool.clone());
            match report_tick(
                &pool,
                &ledger,
                &client,
                &url,
                secret.as_bytes(),
                signer,
                now_seconds(),
            )
            .await
            {
                Ok(advanced) if advanced > 0 => {
                    tracing::info!(target: "proofmesh.report", advanced, "transport tick advanced items")
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(target: "proofmesh.report", %err, "transport tick failed")
                }
            }
        }
    })
}
