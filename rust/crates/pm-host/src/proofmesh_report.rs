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

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
/// The receiver rejects request bodies above 65536 bytes (`handler_post.py`),
/// so an oversized payload is a local rejection before we ever send it.
pub const MAX_REQUEST_BYTES: u64 = 64 * 1024;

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

/// HTTPS-only per contract. Loopback plaintext is allowed **only** for the
/// literal-loopback test receivers, decided on the parsed IP — never on a
/// hostname prefix (a DNS name starting with `127.` must not qualify). The
/// origin must carry no userinfo, query, fragment or non-root path: one
/// normalised URL is built and its exact target is what gets signed.
fn receiver_origin(base_url: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(base_url).ok()?;
    let loopback = match url.host_str() {
        Some("localhost") => true,
        Some(host) => host
            .trim_matches(|c| c == '[' || c == ']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
        None => false,
    };
    let allowed_scheme = url.scheme() == "https" || (url.scheme() == "http" && loopback);
    if !allowed_scheme
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return None;
    }
    Some(url)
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
    report_tick_with_stop(pool, ledger, client, base_url, secret, signer, now, None).await
}

/// Validated tick entrypoint shared by [`report_tick`] and the background loop
/// (review blocking 1: the loop must not bypass the origin, ledger-switch and
/// secret guards). `stop` is checked between items.
#[allow(clippy::too_many_arguments)]
pub async fn report_tick_with_stop(
    pool: &PgPoolHandle,
    ledger: &dyn ScoreLedgerRepository,
    client: &reqwest::Client,
    base_url: &str,
    secret: &[u8],
    signer: u64,
    now: f64,
    stop: Option<watch::Receiver<bool>>,
) -> Result<usize, DataError> {
    if !report_enabled(pool).await? {
        return Ok(0);
    }
    // `goldbach_report_enabled` is the *outbound* stop switch. The ledger
    // switch only decides whether a verdict can be applied locally, so it is
    // checked before sending too: otherwise a batch could be accepted
    // remotely while local state stays pending and every later tick re-sends
    // it (review T6). Turning the ledger off therefore parks the queue instead
    // of half-committing it.
    if !ledger.score_ledger_enabled().await? {
        tracing::warn!(
            target: "proofmesh.report",
            "ledger switch off; report queue parked before any send"
        );
        return Ok(0);
    }
    let Some(origin) = receiver_origin(base_url) else {
        // Never log the raw configured value: it may carry credentials.
        tracing::warn!(
            target: "proofmesh.report",
            "receiver URL refused (https origin required; loopback plaintext only for literal-loopback test receivers)"
        );
        return Ok(0);
    };
    let origin = origin.as_str().trim_end_matches('/').to_string();
    if secret.is_empty() {
        tracing::warn!(
            target: "proofmesh.report",
            "signing secret missing or empty; report queue parked"
        );
        return Ok(0);
    }
    let stop = stop.map(std::sync::Mutex::new);
    match with_session_advisory_lock(pool, TICK_LOCK_KEY, || {
        report_tick_inner(pool, client, &origin, secret, signer, now, stop.as_ref())
    })
    .await?
    {
        Some(advanced) => Ok(advanced),
        None => Ok(0),
    }
}

/// Resolve the member id of every UID in a frozen request body against the
/// roster captured at freeze time. Returns `None` unless every member maps.
fn uid_members_for_body(body: &str, roster: &Roster) -> Option<Vec<(u64, String)>> {
    let value: Value = serde_json::from_str(body).ok()?;
    let members = value.get("members")?.as_array()?;
    if members.is_empty() {
        return None;
    }
    let uid_to_member: std::collections::BTreeMap<u64, &str> = roster
        .iter()
        .map(|(member, (uid, _))| (*uid, member.as_str()))
        .collect();
    let mut mapping = Vec::with_capacity(members.len());
    for member in members {
        let uid = member.get("uid")?.as_u64()?;
        let member_id = uid_to_member.get(&uid)?;
        mapping.push((uid, (*member_id).to_string()));
    }
    Some(mapping)
}

struct ItemStateUpdate<'a> {
    desk: Option<&'a str>,
    receipt_key: &'a str,
    reported: bool,
    attempts: u32,
    stuck: bool,
    frozen_body: Option<&'a str>,
    frozen_uid_members: Option<&'a [(u64, String)]>,
}

/// Persist one item's transport-state fields, reloading the latest staging
/// document so ledger-applied confirmed state is never clobbered (T2).
async fn persist_item_state(
    pool: &PgPoolHandle,
    update: ItemStateUpdate<'_>,
) -> Result<bool, DataError> {
    let ItemStateUpdate {
        desk,
        receipt_key,
        reported,
        attempts,
        stuck,
        frozen_body,
        frozen_uid_members,
    } = update;
    for _ in 0..3 {
        let mut snapshot = load_staging_snapshot(pool).await?;
        let Some(item) = snapshot
            .doc
            .items
            .iter_mut()
            .find(|item| item.receipt_key == receipt_key && item.desk.as_deref() == desk)
        else {
            return Ok(false);
        };
        item.reported = reported;
        item.report_attempts = attempts;
        item.report_stuck = stuck;
        if let Some(body) = frozen_body {
            item.frozen_request_body = Some(body.to_string());
        }
        if let Some(mapping) = frozen_uid_members {
            item.frozen_uid_members = Some(mapping.to_vec());
        }
        if save_staging_cas(pool, &snapshot.doc, snapshot.version).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
async fn report_tick_inner(
    pool: &PgPoolHandle,
    client: &reqwest::Client,
    base_url: &str,
    secret: &[u8],
    signer: u64,
    now: f64,
    stop: Option<&std::sync::Mutex<watch::Receiver<bool>>>,
) -> Result<usize, DataError> {
    const TICK_BUDGET: Duration = Duration::from_secs(240);
    let started = Instant::now();
    let snapshot = load_staging_snapshot(pool).await?;
    let mut member_ids: Vec<String> = snapshot
        .doc
        .items
        .iter()
        .filter(|item| reportable(item))
        .flat_map(|item| item.ratio_vector.keys().cloned())
        .collect();
    // Cold-start fallback (#507 hard-injury 3): a brand-new ledger has no
    // balances, so ratio vectors are empty and the first split would never be
    // reportable. Fall back to an equal split over every bound member so the
    // first batch can post instead of deadlocking at zero.
    let fallback_ids: Vec<String> = pm_data::problem_pass::bound_member_ids(pool)
        .await
        .unwrap_or_default();
    for id in &fallback_ids {
        if !member_ids.contains(id) {
            member_ids.push(id.clone());
        }
    }
    member_ids.sort();
    member_ids.dedup();
    if member_ids.is_empty() {
        return Ok(0);
    }
    let roster: Roster = cluster_roster(pool, &member_ids).await?;
    let mut advanced = 0usize;
    for original in &snapshot.doc.items {
        if !reportable(original) {
            continue;
        }
        if started.elapsed() > TICK_BUDGET {
            tracing::warn!(target: "proofmesh.report", "tick budget reached; remaining items deferred");
            break;
        }
        let stopped = match stop {
            Some(rx) => match rx.lock() {
                Ok(receiver) => *receiver.borrow(),
                // A poisoned mutex still reflects a stop request conservatively.
                Err(_) => true,
            },
            None => false,
        };
        if stopped {
            break;
        }
        let mut reported = original.reported;
        let mut attempts = original.report_attempts;
        let mut stuck = original.report_stuck;
        let mut changed = false;
        // T7: the request body is frozen at the first send and reused verbatim
        // on every retry, so a roster that grew in the meantime cannot rebuild
        // a different body and trip the receiver's (desk, submission_id) conflict.
        let mut frozen_body = original.frozen_request_body.clone();
        let mut frozen_uid_members = original.frozen_uid_members.clone();
        if attempts >= MAX_REPORT_ATTEMPTS {
            stuck = true;
            changed = true;
        } else if let Some(identity) = identity_for(original) {
            let body_result: Result<String, String> = match frozen_body.clone() {
                Some(frozen) => Ok(frozen),
                None => {
                    let shares: std::collections::BTreeMap<String, f64> =
                        if original.ratio_vector.is_empty() && !fallback_ids.is_empty() {
                            let n = fallback_ids.len() as f64;
                            fallback_ids.iter().map(|id| (id.clone(), 1. / n)).collect()
                        } else {
                            original.ratio_vector.clone()
                        };
                    let payload = build_distribution_payload(
                        &identity,
                        original.total_points.unwrap_or_default(),
                        &shares,
                        &roster,
                    );
                    if payload.members.is_empty() {
                        // Nothing splittable against the known roster: keep
                        // staged, do not burn attempts on an empty batch.
                        continue;
                    }
                    serde_json::to_string(&payload).map_err(|err| err.to_string())
                }
            };
            match body_result {
                Err(err) => {
                    tracing::warn!(target: "proofmesh.report", %err, "payload serialization failed");
                    attempts += 1;
                    changed = true;
                }
                Ok(body) => {
                    frozen_body = Some(body.clone());
                    changed = true;
                    if frozen_uid_members.is_none() {
                        if let Some(mapping) = uid_members_for_body(&body, &roster) {
                            frozen_uid_members = Some(mapping);
                            changed = true;
                        }
                    }
                    // Persist the frozen body BEFORE the first send so a crash
                    // after the receiver succeeds cannot lose it and force a
                    // re-send with a different body (review: persist-then-send).
                    if original.frozen_request_body.is_none() {
                        let _ = persist_item_state(
                            pool,
                            ItemStateUpdate {
                                desk: Some(&identity.desk),
                                receipt_key: &original.receipt_key,
                                reported,
                                attempts,
                                stuck,
                                frozen_body: Some(&body),
                                frozen_uid_members: frozen_uid_members.as_deref(),
                            },
                        )
                        .await;
                    }
                    // An oversized body is a local rejection: the receiver would
                    // answer 400 anyway, so do not burn a network attempt on it.
                    if body.len() as u64 > MAX_REQUEST_BYTES {
                        tracing::warn!(
                            target: "proofmesh.report",
                            len = body.len(),
                            "distribution payload exceeds the receiver request limit"
                        );
                        attempts += 1;
                    } else {
                        // Sign immediately before each send: a long backlog must not
                        // reuse the tick-start timestamp past the receiver's window.
                        let sign_time = now_seconds().max(now).max(0.) as u64;
                        let (time_header, signature) =
                            sign_headers(secret, "POST", DISTRIBUTIONS_PATH, sign_time, &body);
                        let response = client
                            .post(format!("{base_url}{}", DISTRIBUTIONS_PATH))
                            .header("X-PM-Uid", signer.to_string())
                            .header("X-PM-Time", time_header)
                            .header("X-PM-Signature", signature)
                            .header("Content-Type", "application/json")
                            .body(body)
                            .send()
                            .await;
                        let mut outcome: Option<ReportOutcome> = None;
                        match response {
                            Err(err) => {
                                tracing::warn!(target: "proofmesh.report", %err, "receiver send failed");
                                attempts += 1;
                                changed = true;
                            }
                            Ok(response) => {
                                // 429 is not a success status: check it first so the
                                // rate-limit branch is reachable and attempts are
                                // not burned (review blocking 2).
                                if response.status().as_u16() == 429 {
                                    tracing::warn!(target: "proofmesh.report", "receiver rate limited; remaining items deferred");
                                    break;
                                }
                                if !response.status().is_success() {
                                    tracing::warn!(
                                        target: "proofmesh.report",
                                        status = response.status().as_u16(),
                                        "receiver returned a non-success status"
                                    );
                                    attempts += 1;
                                    changed = true;
                                } else if response
                                    .content_length()
                                    .is_some_and(|len| len > MAX_RESPONSE_BYTES)
                                {
                                    attempts += 1;
                                    changed = true;
                                } else {
                                    match read_body_capped(response).await {
                                        Err(err) => {
                                            tracing::warn!(target: "proofmesh.report", %err, "receiver body rejected");
                                            attempts += 1;
                                            changed = true;
                                        }
                                        Ok(bytes) => match String::from_utf8(bytes) {
                                            Err(err) => {
                                                tracing::warn!(target: "proofmesh.report", %err, "receiver body not utf-8");
                                                attempts += 1;
                                                changed = true;
                                            }
                                            Ok(text) => match serde_json::from_str::<Value>(&text)
                                                .map_err(|err| err.to_string())
                                                .and_then(|json| {
                                                    parse_report_response(&json)
                                                        .map_err(|err| err.to_string())
                                                }) {
                                                Ok(parsed) => outcome = Some(parsed),
                                                Err(message) => {
                                                    tracing::warn!(target: "proofmesh.report", %message, "receiver verdict unparsable");
                                                    attempts += 1;
                                                    changed = true;
                                                }
                                            },
                                        },
                                    }
                                }
                            }
                        }
                        if let Some(outcome) = outcome {
                            match outcome {
                                ReportOutcome::Posted { .. }
                                | ReportOutcome::NoCredit
                                | ReportOutcome::Reversed => {
                                    let applied = apply_report_result(
                                        pool,
                                        &identity.desk,
                                        &identity.submission_id,
                                        &outcome,
                                        &roster,
                                        now,
                                    )
                                    .await;
                                    match applied {
                                        Ok(ApplyOutcome::Applied) => {
                                            reported = true;
                                            changed = true;
                                        }
                                        Ok(_) => {
                                            tracing::warn!(
                                                target: "proofmesh.report",
                                                receipt_key = %original.receipt_key,
                                                "report verdict not applied; batch kept for retry"
                                            );
                                        }
                                        Err(err) => {
                                            tracing::warn!(
                                                target: "proofmesh.report",
                                                %err,
                                                receipt_key = %original.receipt_key,
                                                "verdict apply failed; batch kept for retry"
                                            );
                                            attempts += 1;
                                            changed = true;
                                        }
                                    }
                                }
                                ReportOutcome::Pending => {
                                    attempts += 1;
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        if changed {
            match persist_item_state(
                pool,
                ItemStateUpdate {
                    desk: original.desk.as_deref(),
                    receipt_key: &original.receipt_key,
                    reported,
                    attempts,
                    stuck,
                    frozen_body: frozen_body.as_deref(),
                    frozen_uid_members: frozen_uid_members.as_deref(),
                },
            )
            .await
            {
                Ok(true) => advanced += 1,
                Ok(false) => tracing::warn!(
                    target: "proofmesh.report",
                    receipt_key = %original.receipt_key,
                    "item state was not persisted (missing item or CAS conflict)"
                ),
                Err(err) => tracing::warn!(
                    target: "proofmesh.report",
                    %err,
                    receipt_key = %original.receipt_key,
                    "item state persist failed"
                ),
            }
        }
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
        // Fail closed: `unwrap_or_default` would silently drop the timeout and
        // the redirect refusal, i.e. send signed batches with no policy at all.
        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
        else {
            tracing::error!(
                target: "proofmesh.report",
                "report client construction failed; loop not started"
            );
            return;
        };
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
            // Strict UTF-8: a non-Unicode secret is refused rather than lossily
            // converted; an empty secret is rejected by the shared guard.
            let Ok(secret) = std::env::var(SECRET_ENV) else {
                continue;
            };
            let ledger = PgRepositories::new(pool.clone());
            match report_tick_with_stop(
                &pool,
                &ledger,
                &client,
                &url,
                secret.as_bytes(),
                signer,
                now_seconds(),
                Some(shutdown_rx.clone()),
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

#[cfg(test)]
mod tests {
    use super::{receiver_origin, uid_members_for_body};
    use pm_data::goldbach_report::Roster;

    #[test]
    fn frozen_uid_members_require_every_body_uid_to_map() {
        let roster: Roster = [
            ("m-a".to_string(), (101, "alice".to_string())),
            ("m-b".to_string(), (102, "bob".to_string())),
        ]
        .into_iter()
        .collect();
        let both = r#"{"members":[{"uid":101},{"uid":102}]}"#;
        assert_eq!(
            uid_members_for_body(both, &roster),
            Some(vec![(101, "m-a".to_string()), (102, "m-b".to_string())])
        );
        let partial: Roster = [("m-a".to_string(), (101, "alice".to_string()))]
            .into_iter()
            .collect();
        assert_eq!(uid_members_for_body(both, &partial), None);
        assert_eq!(uid_members_for_body(r#"{"members":[]}"#, &roster), None);
        assert_eq!(uid_members_for_body("{bad", &Roster::new()), None);
    }

    #[test]
    fn receiver_origin_accepts_https_and_literal_loopback() {
        assert!(receiver_origin("https://receiver.example").is_some());
        assert!(receiver_origin("http://127.0.0.1:8080").is_some());
        assert!(receiver_origin("http://[::1]:8080").is_some());
    }

    #[test]
    fn receiver_origin_refuses_credentials_paths_and_hostname_spoofing() {
        // userinfo / non-root path / query / fragment are never a valid origin.
        assert!(receiver_origin("https://user:pass@receiver.example").is_none());
        assert!(receiver_origin("https://receiver.example/api").is_none());
        assert!(receiver_origin("https://receiver.example?x=1").is_none());
        assert!(receiver_origin("https://receiver.example#frag").is_none());
        // A DNS name starting with "127." must NOT qualify as loopback.
        assert!(receiver_origin("http://127.evil.example").is_none());
        // Plaintext to a non-loopback host is refused.
        assert!(receiver_origin("http://receiver.example").is_none());
        // Garbage is refused.
        assert!(receiver_origin("not a url").is_none());
    }
}
