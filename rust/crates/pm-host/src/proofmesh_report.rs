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
    report_enabled, sign_headers, signer_uid, BatchIdentity, ReportOutcome, Roster,
    DISTRIBUTIONS_PATH,
};
use pm_data::problem_pass::{
    cluster_roster, load_staging, reportable, save_staging, StagedProblemPass,
};
use pm_data::{DataError, PgPoolHandle, PgRepositories, ScoreLedgerRepository};
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

pub const SECRET_ENV: &str = "PROOFMESH_REPORT_SECRET";
pub const MAX_REPORT_ATTEMPTS: u32 = 10;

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

/// One transport tick: advance every reportable staging item against the
/// receiver. Returns how many items changed state (reported, retried or
/// marked stuck).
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
    let mut staging = load_staging(pool).await?;
    let mut member_ids: Vec<String> = staging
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
    for item in staging.items.iter_mut() {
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
        if !response.status().is_success() {
            item.report_attempts += 1;
            advanced += 1;
            continue;
        }
        let text = response
            .text()
            .await
            .map_err(|err| DataError::Decode(err.to_string()))?;
        let json: Value =
            serde_json::from_str(&text).map_err(|err| DataError::Decode(err.to_string()))?;
        let outcome = parse_report_response(&json)?;
        match outcome {
            ReportOutcome::Posted { .. } | ReportOutcome::NoCredit => {
                apply_report_result(
                    pool,
                    ledger,
                    &identity.desk,
                    &identity.submission_id,
                    &outcome,
                    &roster,
                    now,
                )
                .await?;
                item.reported = true;
                advanced += 1;
            }
            ReportOutcome::Pending => {
                item.report_attempts += 1;
                advanced += 1;
            }
        }
    }
    save_staging(pool, &staging).await?;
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
