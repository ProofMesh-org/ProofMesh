use pm_data::{DataError, PointsRepository};
use pm_domain::checkpoint::{CheckpointEvent, CheckpointOutcome, CHECKPOINT_TARGET};
use pm_domain::DomainError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SCORING_MODE_KEY: &str = "scoring_mode";
const SCORING_MODE_CACHE_TTL: Duration = Duration::from_secs(5);

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PublicPointsHighlight {
    badge: String,
    title: String,
    summary: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PublicPointsMember {
    member: String,
    total_score: f64,
    impact_score: f64,
    effort_score: f64,
    solve_score: f64,
    compute_score: f64,
    verified_leaves: u64,
    accepted_decompositions: u64,
    share_pct: f64,
    online: bool,
    models: Vec<String>,
    harnesses: Vec<String>,
    verified_lines: u64,
    verify_calls: u64,
    compile_seconds: f64,
    self_reported_input_tokens: u64,
    self_reported_output_tokens: u64,
    assisted_handoffs: u64,
    useful_replan_triggers: u64,
    sessions: u64,
    active_minutes: f64,
    active_seconds: f64,
    research_events: u64,
    research_self_reported_tokens: u64,
    self_reported_tokens: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PublicPointsLeaderboard {
    tasks_total: u64,
    tasks_merged: u64,
    members: Vec<PublicPointsMember>,
    models: Vec<String>,
    harnesses: Vec<String>,
    scoring_formula: String,
    leaderboard_markdown: String,
    scoring_source: String,
    reward_highlights: Vec<PublicPointsHighlight>,
}

fn points_member_markdown(rows: &[PublicPointsMember]) -> String {
    let mut lines = vec!["### ProofMesh leaderboard".to_string(), String::new()];
    for row in rows {
        lines.push(format!(
            "    {} | {:.2} pts ({:.1}%) | {} leaves, {} decompositions, {} handoffs, {} replan triggers | {} exploration events ({} exploration tokens) | {:.2} active min [SERVER-MEASURED] | {} tokens [SELF-REPORTED]",
            row.member.split_whitespace().collect::<Vec<_>>().join(" "),
            row.total_score,
            row.share_pct,
            row.verified_leaves,
            row.accepted_decompositions,
            row.assisted_handoffs,
            row.useful_replan_triggers,
            row.research_events,
            row.research_self_reported_tokens,
            row.active_minutes,
            row.self_reported_tokens,
        ));
    }
    if rows.is_empty() {
        lines.push("No contributions yet.".to_string());
    }
    lines.join("\n")
}

/// Decode only the public Points leaderboard contract and rebuild its
/// Markdown from the sanitized member rows.
pub fn sanitize_leaderboard(value: Value) -> Option<Value> {
    let mut board: PublicPointsLeaderboard = serde_json::from_value(value).ok()?;
    board.leaderboard_markdown = points_member_markdown(&board.members);
    serde_json::to_value(board).ok()
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScoringMode {
    #[default]
    Legacy,
    Microservice,
}

impl ScoringMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Microservice => "microservice",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ScoringSetting {
    pub value: ScoringMode,
    pub startup: ScoringMode,
    pub overridden: bool,
    pub version: i64,
}

/// Lock-free Prometheus counters for Points outbox anomalies that require
/// operator visibility or reconciliation (`M-08`).
#[derive(Debug, Default)]
pub struct PointsOutboxMetrics {
    conflict_409_total: AtomicU64,
    rejected_4xx_total: AtomicU64,
    auth_failed_total: AtomicU64,
    malformed_2xx_total: AtomicU64,
    invalid_2xx_total: AtomicU64,
    legacy_pool_budget_total: AtomicU64,
    defer_error_total: AtomicU64,
    repeated_4xx_total: AtomicU64,
}

impl PointsOutboxMetrics {
    fn record_conflict_409(&self, repeated: bool) {
        self.conflict_409_total.fetch_add(1, Ordering::Relaxed);
        if repeated {
            self.repeated_4xx_total.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_rejected_4xx(&self, repeated: bool) {
        self.rejected_4xx_total.fetch_add(1, Ordering::Relaxed);
        if repeated {
            self.repeated_4xx_total.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_auth_failed(&self) {
        self.auth_failed_total.fetch_add(1, Ordering::Relaxed);
    }

    fn record_malformed_2xx(&self) {
        self.malformed_2xx_total.fetch_add(1, Ordering::Relaxed);
    }

    fn record_invalid_2xx(&self) {
        self.invalid_2xx_total.fetch_add(1, Ordering::Relaxed);
    }

    fn record_legacy_pool_budget(&self) {
        self.legacy_pool_budget_total
            .fetch_add(1, Ordering::Relaxed);
    }

    fn record_defer_error(&self) {
        self.defer_error_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn append_metrics(&self, out: &mut String) {
        const ANOMALIES: &str = "proofmesh_rust_points_outbox_anomalies_total";
        const REPEATED: &str = "proofmesh_rust_points_outbox_repeated_4xx_total";
        let _ = writeln!(
            out,
            "# HELP {ANOMALIES} Points outbox delivery anomalies requiring operator visibility or reconciliation."
        );
        let _ = writeln!(out, "# TYPE {ANOMALIES} counter");
        for (kind, counter) in [
            ("conflict_409", &self.conflict_409_total),
            ("rejected_4xx", &self.rejected_4xx_total),
            ("auth_failed", &self.auth_failed_total),
            ("malformed_2xx", &self.malformed_2xx_total),
            ("invalid_2xx", &self.invalid_2xx_total),
            ("legacy_pool_budget", &self.legacy_pool_budget_total),
            ("defer_error", &self.defer_error_total),
        ] {
            let value = counter.load(Ordering::Relaxed);
            let _ = writeln!(out, "{ANOMALIES}{{kind=\"{kind}\"}} {value}");
        }
        let _ = writeln!(
            out,
            "# HELP {REPEATED} Points outbox 4xx deliveries reaching the repeated-attempt operator escalation threshold."
        );
        let _ = writeln!(out, "# TYPE {REPEATED} counter");
        let _ = writeln!(
            out,
            "{REPEATED} {}",
            self.repeated_4xx_total.load(Ordering::Relaxed)
        );
    }
}

fn data_error_kind(err: &DataError) -> &'static str {
    match err {
        DataError::NotFound(_) => "not_found",
        DataError::Conflict(_) => "conflict",
        DataError::ReclaimCooldown(_) => "reclaim_cooldown",
        DataError::InvalidInput(_) => "invalid_input",
        DataError::Forbidden(_) => "forbidden",
        DataError::InvalidGitHubSession => "invalid_github_session",
        DataError::PoolTimeout(_) => "pool_timeout",
        DataError::Unavailable(_) => "unavailable",
        DataError::Query(_) => "query",
        DataError::Decode(_) => "decode",
        DataError::PlannerCooldown(_) => "planner_cooldown",
        DataError::FeedbackLimit => "feedback_limit",
        DataError::TooManyRequests(_) => "too_many_requests",
    }
}

fn emit_outbox_anomaly_checkpoint(
    stage: &str,
    event_id: i64,
    attempts: i32,
    status: Option<u16>,
    error: Option<&str>,
    anomaly: &str,
) {
    if !tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        return;
    }
    let mut ev = CheckpointEvent::new("background", "points_outbox", stage)
        .outcome(CheckpointOutcome::Error)
        .claim_id(Some(event_id.to_string()))
        .anomaly(anomaly)
        .detail_kv("event_id", serde_json::json!(event_id))
        .detail_kv("attempts", serde_json::json!(attempts));
    if let Some(status) = status {
        ev = ev.detail_kv("status", serde_json::json!(status));
    }
    if let Some(err) = error {
        ev = ev.error_code(Some(err.to_string()));
    }
    tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %ev.to_json_line());
}

pub struct PointsRuntime {
    repo: Arc<dyn PointsRepository>,
    startup: ScoringMode,
    client: Option<PointsServiceClient>,
    pmev_token: Option<String>,
    outbox_metrics: Arc<PointsOutboxMetrics>,
    mode_cache: Mutex<Option<(Instant, ScoringMode)>>,
}

impl std::fmt::Debug for PointsRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PointsRuntime")
            .field("startup", &self.startup)
            .field("configured", &self.configured())
            .finish_non_exhaustive()
    }
}

impl PointsRuntime {
    pub fn new(
        repo: Arc<dyn PointsRepository>,
        startup: ScoringMode,
        client: Option<PointsServiceClient>,
    ) -> Self {
        Self {
            repo,
            startup,
            client,
            pmev_token: None,
            outbox_metrics: Arc::default(),
            mode_cache: Mutex::new(None),
        }
    }

    pub fn outbox_metrics(&self) -> &Arc<PointsOutboxMetrics> {
        &self.outbox_metrics
    }

    pub fn with_pmev_token(mut self, token: Option<String>) -> Self {
        self.pmev_token = token.filter(|token| !token.trim().is_empty());
        self
    }

    pub fn pmev_token(&self) -> Option<&str> {
        self.pmev_token.as_deref()
    }

    pub fn repository(&self) -> &dyn PointsRepository {
        self.repo.as_ref()
    }

    pub fn configured(&self) -> bool {
        self.client.is_some()
    }

    pub async fn setting(&self) -> Result<ScoringSetting, DomainError> {
        let record = self
            .repo
            .points_runtime_setting()
            .await
            .map_err(DataError::into_domain)?;
        let (value, version) = match record {
            Some(row) => (
                serde_json::from_str::<Option<ScoringMode>>(&row.value_json)
                    .map_err(|_| DomainError::Internal("invalid scoring mode setting".into()))?,
                row.version,
            ),
            None => (None, 0),
        };
        let requested = value.unwrap_or(self.startup);
        let effective = if requested == ScoringMode::Microservice && !self.configured() {
            tracing::error!(
                "microservice scoring is requested but the Points service writer is not configured"
            );
            ScoringMode::Legacy
        } else {
            requested
        };
        let setting = ScoringSetting {
            value: effective,
            startup: self.startup,
            overridden: value.is_some(),
            version,
        };
        *self.mode_cache.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((Instant::now(), setting.value));
        Ok(setting)
    }

    pub async fn set(
        &self,
        expected: Option<i64>,
        value: Option<ScoringMode>,
    ) -> Result<ScoringSetting, DomainError> {
        if value.unwrap_or(self.startup) == ScoringMode::Microservice && !self.configured() {
            return Err(DomainError::BadRequest(
                "points service is not configured".into(),
            ));
        }
        let expected = match expected {
            Some(version) if version >= 0 => version,
            Some(_) => return Err(DomainError::BadRequest("invalid settings version".into())),
            None => self.setting().await?.version,
        };
        let json = serde_json::to_string(&value)
            .map_err(|_| DomainError::Internal("invalid scoring mode".into()))?;
        let record = self
            .repo
            .save_runtime_setting_cas(SCORING_MODE_KEY, expected, &json)
            .await
            .map_err(DataError::into_domain)?;
        let setting = ScoringSetting {
            value: value.unwrap_or(self.startup),
            startup: self.startup,
            overridden: value.is_some(),
            version: record.version,
        };
        *self.mode_cache.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((Instant::now(), setting.value));
        Ok(setting)
    }

    pub async fn mode(&self) -> ScoringMode {
        {
            let guard = self.mode_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_at, mode)) = *guard {
                if cached_at.elapsed() < SCORING_MODE_CACHE_TTL {
                    return mode;
                }
            }
        }
        self.setting()
            .await
            .map_or(ScoringMode::Legacy, |record| record.value)
    }

    pub fn client(&self) -> Option<&PointsServiceClient> {
        self.client.as_ref()
    }

    pub async fn active_client(&self) -> Option<&PointsServiceClient> {
        let client = self.client()?;
        (self.mode().await == ScoringMode::Microservice).then_some(client)
    }

    pub async fn incentive_policy(&self) -> Option<Value> {
        self.active_client().await?.incentive_policy().await
    }

    pub async fn lease_bonus(&self, member: &str) -> i64 {
        let Some(client) = self.active_client().await else {
            return 0;
        };
        let Some(snapshot) = client.quota(member).await else {
            return 0;
        };
        if snapshot["user_id"].as_str() != Some(member) {
            return 0;
        }
        snapshot["extra_leases"].as_i64().unwrap_or(0).clamp(0, 4)
    }

    pub async fn leaderboard(&self) -> Option<Value> {
        let board = self.active_client().await?.leaderboard().await?;
        (board["scoring_source"] == "proofmesh-points")
            .then(|| sanitize_leaderboard(board))
            .flatten()
    }

    pub async fn proof_reward(
        &self,
        node_id: &str,
        node_version: i32,
        member_id: &str,
    ) -> Option<Value> {
        let result = self
            .repo
            .points_proof_reward(node_id, node_version, member_id)
            .await
            .ok()
            .flatten()?;
        Some(serde_json::json!({
            "granted": result["granted"],
            "awarded_score": result["awarded_score"],
            "decision_code": result["decision_code"],
            "encouragement": result["encouragement"],
        }))
    }

    async fn defer_claim_or_record_anomaly(
        &self,
        event_id: i64,
        attempts: i32,
        retry_after_secs: u64,
        status: Option<u16>,
        context: &'static str,
    ) {
        if let Err(err) = self
            .repo
            .defer_points_claim(event_id, attempts, retry_after_secs)
            .await
        {
            self.outbox_metrics.record_defer_error();
            let error_kind = data_error_kind(&err);
            let redacted = pm_domain::redact_checkpoint_text(&err.to_string());
            tracing::warn!(
                event_id,
                attempts,
                status = ?status,
                error_kind,
                error = %redacted,
                context,
                "failed to defer points claim; retaining default backoff"
            );
            emit_outbox_anomaly_checkpoint(
                "outbox.defer_error",
                event_id,
                attempts,
                status,
                Some(error_kind),
                "points_outbox_defer_error",
            );
        }
    }

    async fn handle_client_4xx_claim(
        &self,
        event_id: i64,
        attempts: i32,
        status: u16,
        is_conflict: bool,
    ) {
        let repeated = attempts >= 5;
        let (context, anomaly) = if is_conflict {
            self.outbox_metrics.record_conflict_409(repeated);
            ("http_409_conflict", "points_outbox_repeated_409")
        } else {
            self.outbox_metrics.record_rejected_4xx(repeated);
            ("http_4xx_rejected", "points_outbox_repeated_4xx")
        };
        self.defer_claim_or_record_anomaly(
            event_id,
            attempts,
            MAX_SHORTFALL_RETRY_AFTER_SECS,
            Some(status),
            context,
        )
        .await;
        if repeated {
            tracing::error!(
                event_id,
                attempts,
                status,
                kind = context,
                "points claim repeatedly rejected with 4xx; requires operator reconciliation"
            );
            emit_outbox_anomaly_checkpoint(
                "outbox.repeated_4xx",
                event_id,
                attempts,
                Some(status),
                Some(context),
                anomaly,
            );
        } else {
            tracing::warn!(
                event_id,
                attempts,
                status,
                kind = context,
                defer_secs = MAX_SHORTFALL_RETRY_AFTER_SECS,
                "points claim rejected with 4xx; deferring and skipping to next claim"
            );
        }
    }

    pub async fn flush_claims(&self) -> Result<usize, DataError> {
        const MAX_OUTBOX_BATCH: usize = 16;
        const MAX_UNQUOTED_SHORTFALLS_PER_TICK: usize = 4;

        let Some(client) = self.client().filter(|client| client.outbox_available()) else {
            return Ok(0);
        };
        let mut processed = 0usize;
        let mut unquoted_shortfalls = 0usize;
        for _ in 0..MAX_OUTBOX_BATCH {
            let Some(event) = self.repo.next_points_claim().await? else {
                break;
            };
            match client.try_claim(&event.payload).await {
                Ok(result) => match validate_claim_decision(&event.payload, &result) {
                    ClaimDecisionVerdict::Invalid => {
                        self.outbox_metrics.record_invalid_2xx();
                        tracing::warn!(
                            event_id = event.event_id,
                            attempts = event.attempts,
                            "points claim returned semantically invalid 2xx decision; retaining in outbox"
                        );
                        emit_outbox_anomaly_checkpoint(
                            "outbox.invalid_2xx",
                            event.event_id,
                            event.attempts,
                            Some(200),
                            None,
                            "points_outbox_invalid_2xx",
                        );
                        continue;
                    }
                    ClaimDecisionVerdict::LegacyPoolBudget => {
                        self.outbox_metrics.record_legacy_pool_budget();
                        tracing::error!(
                            event_id = event.event_id,
                            attempts = event.attempts,
                            "upstream proofmesh-points returned legacy REJECTED_POOL_BUDGET; upgrade proofmesh-points to Wave 1A and reconcile"
                        );
                        emit_outbox_anomaly_checkpoint(
                            "outbox.legacy_pool_budget",
                            event.event_id,
                            event.attempts,
                            Some(200),
                            Some("REJECTED_POOL_BUDGET"),
                            "points_outbox_legacy_pool_budget",
                        );
                        self.defer_claim_or_record_anomaly(
                            event.event_id,
                            event.attempts,
                            MAX_SHORTFALL_RETRY_AFTER_SECS,
                            Some(200),
                            "legacy_pool_budget",
                        )
                        .await;
                        continue;
                    }
                    ClaimDecisionVerdict::ValidTerminal => {
                        self.repo
                            .complete_points_claim(event.event_id, &result)
                            .await?;
                        processed += 1;
                    }
                },
                Err(ClaimDeliveryError::PoolShortfall {
                    retry_after_secs,
                    scope,
                }) => {
                    self.defer_claim_or_record_anomaly(
                        event.event_id,
                        event.attempts,
                        retry_after_secs,
                        Some(429),
                        "pool_shortfall",
                    )
                    .await;
                    match scope {
                        ShortfallScope::UnquotedOnly => {
                            unquoted_shortfalls += 1;
                            tracing::warn!(
                                event_id = event.event_id,
                                attempts = event.attempts,
                                retry_after_secs,
                                scope = "unquoted_only",
                                shortfalls_in_tick = unquoted_shortfalls,
                                "points claim deferred due to unquoted pool shortfall"
                            );
                            if unquoted_shortfalls >= MAX_UNQUOTED_SHORTFALLS_PER_TICK {
                                break;
                            }
                            continue;
                        }
                        ShortfallScope::PoolExhausted => {
                            tracing::warn!(
                                event_id = event.event_id,
                                attempts = event.attempts,
                                retry_after_secs,
                                scope = "pool_exhausted",
                                "points claim deferred; pool exhausted for current tick"
                            );
                            break;
                        }
                    }
                }
                Err(ClaimDeliveryError::Unprocessable) => {
                    let repeated = event.attempts >= 5;
                    self.outbox_metrics.record_rejected_4xx(repeated);
                    emit_outbox_anomaly_checkpoint(
                        "outbox.parked_422",
                        event.event_id,
                        event.attempts,
                        Some(422),
                        Some("http_422_unprocessable"),
                        "points_outbox_parked_422",
                    );
                    self.repo
                        .park_rejected_points_claim(event.event_id, event.attempts)
                        .await?;
                    processed += 1;
                    continue;
                }
                Err(ClaimDeliveryError::Conflict { status }) => {
                    self.handle_client_4xx_claim(event.event_id, event.attempts, status, true)
                        .await;
                    continue;
                }
                Err(ClaimDeliveryError::AuthFailed { status }) => {
                    self.outbox_metrics.record_auth_failed();
                    tracing::warn!(
                        event_id = event.event_id,
                        attempts = event.attempts,
                        status,
                        "points claim rejected due to authentication error; stopping outbox tick"
                    );
                    emit_outbox_anomaly_checkpoint(
                        "outbox.auth_failed",
                        event.event_id,
                        event.attempts,
                        Some(status),
                        Some("http_auth_failed"),
                        "points_outbox_auth_failed",
                    );
                    break;
                }
                Err(ClaimDeliveryError::MalformedResponse { status }) => {
                    self.outbox_metrics.record_malformed_2xx();
                    tracing::warn!(
                        event_id = event.event_id,
                        attempts = event.attempts,
                        status,
                        "points claim returned malformed 2xx response; skipping to next claim"
                    );
                    emit_outbox_anomaly_checkpoint(
                        "outbox.malformed_2xx",
                        event.event_id,
                        event.attempts,
                        Some(status),
                        Some("malformed_2xx_json"),
                        "points_outbox_malformed_2xx",
                    );
                    continue;
                }
                Err(ClaimDeliveryError::RetryableUpstream { status }) => {
                    tracing::warn!(
                        event_id = event.event_id,
                        attempts = event.attempts,
                        status,
                        "points claim returned retryable 5xx business error; skipping to next claim"
                    );
                    continue;
                }
                Err(ClaimDeliveryError::Rejected { status }) => {
                    self.handle_client_4xx_claim(event.event_id, event.attempts, status, false)
                        .await;
                    continue;
                }
                Err(ClaimDeliveryError::TransportDown) => {
                    break;
                }
            }
        }
        Ok(processed)
    }

    pub async fn quotes(&self, payload: &Value) -> Option<Value> {
        self.active_client().await?.quotes(payload).await
    }

    pub async fn settlement_cursor(
        &self,
        window_start: &str,
        workers: &[Value],
    ) -> Result<usize, DataError> {
        let roster = serde_json::to_vec(workers)
            .map_err(|error| DataError::InvalidInput(error.to_string()))?;
        let digest = hex::encode(Sha256::digest(roster));
        self.repo
            .points_settlement_cursor(window_start, &digest)
            .await
    }

    pub async fn advance_settlement_cursor(
        &self,
        window_start: &str,
        workers: &[Value],
        next_worker: usize,
    ) -> Result<(), DataError> {
        let roster = serde_json::to_vec(workers)
            .map_err(|error| DataError::InvalidInput(error.to_string()))?;
        let digest = hex::encode(Sha256::digest(roster));
        self.repo
            .advance_points_settlement_cursor(window_start, &digest, next_worker)
            .await
    }
}

const INCENTIVE_POLICY_CACHE_TTL: Duration = Duration::from_secs(15);
const LEADERBOARD_CACHE_TTL: Duration = Duration::from_secs(5);
const QUOTA_CACHE_TTL: Duration = Duration::from_secs(15);
const MAX_QUOTA_CACHE_ENTRIES: usize = 1024;
const CIRCUIT_OPEN_DURATION: Duration = Duration::from_secs(2);
const AUTH_FAILURE_COOLDOWN: Duration = Duration::from_secs(30);
const DEFAULT_SHORTFALL_RETRY_AFTER_SECS: u64 = 30;
const MIN_SHORTFALL_RETRY_AFTER_SECS: u64 = 5;
const MAX_SHORTFALL_RETRY_AFTER_SECS: u64 = 300;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ShortfallScope {
    UnquotedOnly,
    PoolExhausted,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum QuoteRequestError {
    RetryableRace { status: u16 },
    Failed,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum ClaimDeliveryError {
    PoolShortfall {
        retry_after_secs: u64,
        scope: ShortfallScope,
    },
    Unprocessable,
    Conflict {
        status: u16,
    },
    AuthFailed {
        status: u16,
    },
    MalformedResponse {
        status: u16,
    },
    RetryableUpstream {
        status: u16,
    },
    Rejected {
        status: u16,
    },
    TransportDown,
}

struct DomainBreaker {
    retry_after: Mutex<Option<Instant>>,
}

impl DomainBreaker {
    fn new() -> Self {
        Self {
            retry_after: Mutex::new(None),
        }
    }

    fn available(&self) -> bool {
        self.retry_after
            .lock()
            .is_ok_and(|next| next.is_none_or(|deadline| Instant::now() >= deadline))
    }

    fn try_acquire(&self) -> bool {
        let Ok(mut guard) = self.retry_after.lock() else {
            return false;
        };
        if let Some(next) = *guard {
            if Instant::now() < next {
                return false;
            }
            // Hold concurrent callers back while one half-open probe is in flight.
            *guard = Some(Instant::now() + CIRCUIT_OPEN_DURATION);
        }
        true
    }

    fn record_transport_healthy(&self) {
        if let Ok(mut guard) = self.retry_after.lock() {
            *guard = None;
        }
    }

    fn trip(&self) {
        self.trip_for(CIRCUIT_OPEN_DURATION);
    }

    fn trip_for(&self, duration: Duration) {
        if let Ok(mut guard) = self.retry_after.lock() {
            *guard = Some(Instant::now() + duration);
        }
    }

    #[cfg(test)]
    fn expire_for_test(&self) {
        if let Ok(mut guard) = self.retry_after.lock() {
            if guard.is_some() {
                *guard = Instant::now().checked_sub(Duration::from_secs(1));
            }
        }
    }
}

const RETRYABLE_QUOTE_ERROR_CODES: &[&str] = &[
    "QUOTE_EXPIRED_DURING_PROMOTION",
    "QUOTE_EXPIRED_DURING_RENEWAL",
];
const RETRYABLE_CLAIM_ERROR_CODES: &[&str] = &["RETRYABLE_CLOCK_SKEW"];

fn is_retryable_business_error(body: Option<&Value>, allowed_codes: &[&str]) -> bool {
    if allowed_codes.is_empty() {
        return false;
    }
    let Some(body) = body else {
        return false;
    };
    let detail = body.get("detail").filter(|v| v.is_object());
    let source = detail.unwrap_or(body);
    source.get("retryable").and_then(Value::as_bool) == Some(true)
        && source
            .get("code")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|code| allowed_codes.contains(&code))
}

fn parse_pool_shortfall(
    retry_after_header: Option<&str>,
    body: Option<&Value>,
) -> ClaimDeliveryError {
    let detail = body.and_then(|v| v.get("detail")).filter(|v| v.is_object());
    let source = detail.or(body);
    let header_secs = retry_after_header.and_then(|raw| raw.trim().parse::<u64>().ok());
    let body_secs = source
        .and_then(|v| v.get("retry_after_secs"))
        .and_then(|v| {
            v.as_u64().or_else(|| {
                v.as_f64()
                    .filter(|f| *f >= 0.0 && f.is_finite())
                    .map(|f| f.ceil() as u64)
            })
        });
    let retry_after_secs = header_secs
        .or(body_secs)
        .unwrap_or(DEFAULT_SHORTFALL_RETRY_AFTER_SECS)
        .clamp(
            MIN_SHORTFALL_RETRY_AFTER_SECS,
            MAX_SHORTFALL_RETRY_AFTER_SECS,
        );
    // Only classify as unquoted_only when the upstream explicitly identifies a
    // Points RETRYABLE_POOL_SHORTFALL with scope="unquoted_only". Unrecognized
    // 429 responses (e.g. generic proxy rate limits) conservatively stop the tick.
    let is_points_shortfall = source.and_then(|v| v.get("code")).and_then(Value::as_str)
        == Some("RETRYABLE_POOL_SHORTFALL");
    let scope = if is_points_shortfall
        && source.and_then(|v| v.get("scope")).and_then(Value::as_str) == Some("unquoted_only")
    {
        ShortfallScope::UnquotedOnly
    } else {
        ShortfallScope::PoolExhausted
    };
    ClaimDeliveryError::PoolShortfall {
        retry_after_secs,
        scope,
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum ClaimDecisionVerdict {
    ValidTerminal,
    LegacyPoolBudget,
    Invalid,
}

fn is_valid_cent_score(score: f64) -> bool {
    if !score.is_finite() || score.abs() > 1e9 {
        return false;
    }
    let cents = score * 100.0;
    cents.is_finite() && (cents - cents.round()).abs() <= 1e-6
}

fn nonempty_trimmed_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn has_nonempty_trimmed_str(value: Option<&Value>) -> bool {
    nonempty_trimmed_str(value).is_some()
}

fn is_absent_or_null(value: Option<&Value>) -> bool {
    value.is_none_or(Value::is_null)
}

fn validate_claim_decision(request_payload: &Value, response: &Value) -> ClaimDecisionVerdict {
    let Some(expected_key) = nonempty_trimmed_str(request_payload.get("idempotency_key")) else {
        return ClaimDecisionVerdict::Invalid;
    };
    if nonempty_trimmed_str(response.get("idempotency_key")) != Some(expected_key) {
        return ClaimDecisionVerdict::Invalid;
    }
    let Some(claim_type) = request_payload.get("claim_type").and_then(Value::as_str) else {
        return ClaimDecisionVerdict::Invalid;
    };
    if !matches!(
        claim_type,
        "PROOF_SOLVED"
            | "DECOMP_ACCEPTED"
            | "VERIFIER_UPTIME_30M"
            | "REVERSAL"
            | "SPLIT_INVALIDATED"
    ) {
        return ClaimDecisionVerdict::Invalid;
    }
    let Some(actual_user) = nonempty_trimmed_str(response.get("user_id")) else {
        return ClaimDecisionVerdict::Invalid;
    };
    if claim_type == "REVERSAL" {
        if let Some(req_user) = request_payload.get("user_id").filter(|v| !v.is_null()) {
            if nonempty_trimmed_str(Some(req_user)) != Some(actual_user) {
                return ClaimDecisionVerdict::Invalid;
            }
        }
    } else {
        let Some(expected_user) = nonempty_trimmed_str(request_payload.get("user_id")) else {
            return ClaimDecisionVerdict::Invalid;
        };
        if actual_user != expected_user {
            return ClaimDecisionVerdict::Invalid;
        }
    }
    let Some(granted) = response.get("granted").and_then(Value::as_bool) else {
        return ClaimDecisionVerdict::Invalid;
    };
    let Some(decision_code) = response
        .get("decision_code")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ClaimDecisionVerdict::Invalid;
    };
    let Some(awarded_score) = response
        .get("awarded_score")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
    else {
        return ClaimDecisionVerdict::Invalid;
    };

    if claim_type == "REVERSAL" {
        let matched_quote = response.get("matched_quote_id");
        if granted
            && decision_code == "REVERSED"
            && is_valid_cent_score(awarded_score)
            && (awarded_score * 100.0).round() <= -1.0
            && has_nonempty_trimmed_str(response.get("ledger_event_id"))
            && (is_absent_or_null(matched_quote) || has_nonempty_trimmed_str(matched_quote))
        {
            return ClaimDecisionVerdict::ValidTerminal;
        }
        return ClaimDecisionVerdict::Invalid;
    }

    if claim_type == "SPLIT_INVALIDATED" {
        if !is_absent_or_null(response.get("matched_quote_id")) {
            return ClaimDecisionVerdict::Invalid;
        }
        let valid = match (granted, decision_code) {
            (true, "REVERSED") => {
                is_valid_cent_score(awarded_score)
                    && (awarded_score * 100.0).round() <= -1.0
                    && has_nonempty_trimmed_str(response.get("ledger_event_id"))
            }
            (true, "SPLIT_INVALIDATED") | (false, "SPLIT_ALREADY_INVALIDATED") => {
                awarded_score == 0.0 && is_absent_or_null(response.get("ledger_event_id"))
            }
            _ => false,
        };
        return if valid {
            ClaimDecisionVerdict::ValidTerminal
        } else {
            ClaimDecisionVerdict::Invalid
        };
    }

    if granted {
        if !is_valid_cent_score(awarded_score)
            || (awarded_score * 100.0).round() < 1.0
            || !has_nonempty_trimmed_str(response.get("ledger_event_id"))
        {
            return ClaimDecisionVerdict::Invalid;
        }
        let matched_quote = response.get("matched_quote_id");
        let code_ok = match (claim_type, decision_code) {
            ("PROOF_SOLVED" | "DECOMP_ACCEPTED" | "VERIFIER_UPTIME_30M", "GRANTED_REALTIME") => {
                is_absent_or_null(matched_quote)
            }
            ("PROOF_SOLVED" | "DECOMP_ACCEPTED", "GRANTED_LOCKED_QUOTE") => {
                has_nonempty_trimmed_str(matched_quote)
            }
            ("PROOF_SOLVED" | "DECOMP_ACCEPTED", "GRANTED_LEGACY_FALLBACK") => {
                is_absent_or_null(matched_quote) || has_nonempty_trimmed_str(matched_quote)
            }
            _ => false,
        };
        return if code_ok {
            ClaimDecisionVerdict::ValidTerminal
        } else {
            ClaimDecisionVerdict::Invalid
        };
    }

    if awarded_score != 0.0
        || !is_absent_or_null(response.get("ledger_event_id"))
        || !is_absent_or_null(response.get("matched_quote_id"))
    {
        return ClaimDecisionVerdict::Invalid;
    }
    if decision_code == "REJECTED_POOL_BUDGET" {
        return ClaimDecisionVerdict::LegacyPoolBudget;
    }
    let valid_terminal_rejection = match claim_type {
        "PROOF_SOLVED" => matches!(
            decision_code,
            "REJECTED_INVALID_RECEIPT"
                | "REJECTED_TARGET_ALREADY_SETTLED"
                | "REJECTED_ZERO_AWARD"
                | "REJECTED_SUBTREE_MISMATCH"
                | "REJECTED_UNMIGRATED_SUBTREE"
                | "REJECTED_SUBTREE_CAP"
        ),
        "DECOMP_ACCEPTED" => matches!(
            decision_code,
            "REJECTED_INVALID_RECEIPT"
                | "REJECTED_INELIGIBLE_DECOMPOSITION"
                | "REJECTED_TARGET_ALREADY_SETTLED"
                | "REJECTED_ZERO_AWARD"
                | "REJECTED_SUBTREE_MISMATCH"
                | "REJECTED_UNMIGRATED_SUBTREE"
                | "REJECTED_SUBTREE_CAP"
                | "REJECTED_INVALIDATED_SPLIT"
                | "PENDING_SUBTREE_MERGE"
        ),
        "VERIFIER_UPTIME_30M" => matches!(
            decision_code,
            "REJECTED_INVALID_WINDOW_RECEIPT"
                | "REJECTED_WINDOW_ROSTER_MISMATCH"
                | "REJECTED_ENV_FAULT_IN_WINDOW"
                | "REJECTED_TIMEOUT_IN_WINDOW"
                | "REJECTED_VERIFIER_HEALTH"
                | "REJECTED_TARGET_ALREADY_SETTLED"
                | "REJECTED_ZERO_AWARD"
        ),
        _ => false,
    };
    if valid_terminal_rejection {
        ClaimDecisionVerdict::ValidTerminal
    } else {
        ClaimDecisionVerdict::Invalid
    }
}

enum RawResponse {
    Ok(Value),
    MalformedSuccess {
        status: u16,
    },
    RetryableServerError {
        status: u16,
    },
    ClientError {
        status: u16,
        retry_after: Option<String>,
        body: Option<Value>,
    },
    TransportDown,
}

pub struct PointsServiceClient {
    http: reqwest::Client,
    base_url: reqwest::Url,
    token: String,
    read_breaker: DomainBreaker,
    outbox_breaker: DomainBreaker,
    compute_breaker: DomainBreaker,
    policy_cache: Mutex<Option<(Instant, Value)>>,
    leaderboard_cache: Mutex<Option<(Instant, Value)>>,
    leaderboard_refresh: tokio::sync::Mutex<()>,
    quota_cache: Mutex<HashMap<String, (Instant, Value)>>,
}

impl PointsServiceClient {
    pub fn new(url: &str, token: String) -> Result<Self, String> {
        let mut base_url = reqwest::Url::parse(url).map_err(|_| "invalid points service URL")?;
        if !matches!(base_url.scheme(), "http" | "https")
            || base_url.host().is_none()
            || !base_url.username().is_empty()
            || base_url.password().is_some()
            || base_url.query().is_some()
            || base_url.fragment().is_some()
            || token.trim().is_empty()
        {
            return Err("invalid points service URL or token".into());
        }
        let path = format!("{}/", base_url.path().trim_end_matches('/'));
        base_url.set_path(&path);
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(200))
            .timeout(Duration::from_millis(500))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "could not create points service client")?;
        Ok(Self {
            http,
            base_url,
            token,
            read_breaker: DomainBreaker::new(),
            outbox_breaker: DomainBreaker::new(),
            compute_breaker: DomainBreaker::new(),
            policy_cache: Mutex::new(None),
            leaderboard_cache: Mutex::new(None),
            leaderboard_refresh: tokio::sync::Mutex::new(()),
            quota_cache: Mutex::new(HashMap::new()),
        })
    }

    #[cfg(test)]
    pub(crate) fn available(&self) -> bool {
        self.read_breaker.available()
    }

    pub(crate) fn outbox_available(&self) -> bool {
        self.outbox_breaker.available()
    }

    #[cfg(test)]
    fn expire_breakers_for_test(&self) {
        self.read_breaker.expire_for_test();
        self.outbox_breaker.expire_for_test();
        self.compute_breaker.expire_for_test();
    }

    #[cfg(test)]
    fn expire_policy_cache_for_test(&self) {
        if let Ok(mut guard) = self.policy_cache.lock() {
            if let Some((cached_at, _)) = guard.as_mut() {
                if let Some(past) =
                    cached_at.checked_sub(INCENTIVE_POLICY_CACHE_TTL + Duration::from_secs(5))
                {
                    *cached_at = past;
                }
            }
        }
    }

    async fn send_raw(
        &self,
        breaker: &DomainBreaker,
        request: reqwest::RequestBuilder,
        retryable_codes: &[&str],
    ) -> RawResponse {
        if !breaker.try_acquire() {
            return RawResponse::TransportDown;
        }
        let response = match request.bearer_auth(&self.token).send().await {
            Ok(response) => response,
            Err(error) => {
                if error.is_timeout() || error.is_connect() {
                    breaker.trip();
                }
                return RawResponse::TransportDown;
            }
        };
        let status = response.status();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(error) => {
                if error.is_timeout() || error.is_connect() || status.is_server_error() {
                    breaker.trip();
                }
                return RawResponse::TransportDown;
            }
        };
        let parsed = serde_json::from_slice::<Value>(&bytes).ok();
        if status.is_server_error() {
            if status == reqwest::StatusCode::SERVICE_UNAVAILABLE
                && is_retryable_business_error(parsed.as_ref(), retryable_codes)
            {
                breaker.record_transport_healthy();
                return RawResponse::RetryableServerError {
                    status: status.as_u16(),
                };
            }
            breaker.trip();
            return RawResponse::TransportDown;
        }
        if matches!(
            status,
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ) {
            return RawResponse::ClientError {
                status: status.as_u16(),
                retry_after,
                body: parsed,
            };
        }
        // Any received HTTP response < 500 (excluding 401/403 auth failures)
        // proves the transport is healthy and clears a half-open probe cleanly.
        breaker.record_transport_healthy();
        if status.is_success() {
            match parsed {
                Some(value) => RawResponse::Ok(value),
                None => RawResponse::MalformedSuccess {
                    status: status.as_u16(),
                },
            }
        } else {
            RawResponse::ClientError {
                status: status.as_u16(),
                retry_after,
                body: parsed,
            }
        }
    }

    async fn send(
        &self,
        breaker: &DomainBreaker,
        request: reqwest::RequestBuilder,
        retryable_codes: &[&str],
    ) -> Option<Value> {
        match self.send_raw(breaker, request, retryable_codes).await {
            RawResponse::Ok(value) => Some(value),
            RawResponse::MalformedSuccess { .. }
            | RawResponse::RetryableServerError { .. }
            | RawResponse::ClientError { .. }
            | RawResponse::TransportDown => None,
        }
    }

    pub(crate) async fn try_quotes(&self, payload: &Value) -> Result<Value, QuoteRequestError> {
        let Ok(url) = self.base_url.join("v1/quotes") else {
            return Err(QuoteRequestError::Failed);
        };
        match self
            .send_raw(
                &self.read_breaker,
                self.http.post(url).json(payload),
                RETRYABLE_QUOTE_ERROR_CODES,
            )
            .await
        {
            RawResponse::Ok(value) => Ok(value),
            RawResponse::RetryableServerError { status } => {
                Err(QuoteRequestError::RetryableRace { status })
            }
            RawResponse::MalformedSuccess { .. }
            | RawResponse::ClientError { .. }
            | RawResponse::TransportDown => Err(QuoteRequestError::Failed),
        }
    }

    pub async fn quotes(&self, payload: &Value) -> Option<Value> {
        self.try_quotes(payload).await.ok()
    }

    pub async fn try_claim(&self, payload: &Value) -> Result<Value, ClaimDeliveryError> {
        let Ok(url) = self.base_url.join("v1/claims") else {
            return Err(ClaimDeliveryError::TransportDown);
        };
        match self
            .send_raw(
                &self.outbox_breaker,
                self.http.post(url).json(payload),
                RETRYABLE_CLAIM_ERROR_CODES,
            )
            .await
        {
            RawResponse::Ok(value) => Ok(value),
            RawResponse::MalformedSuccess { status } => {
                Err(ClaimDeliveryError::MalformedResponse { status })
            }
            RawResponse::RetryableServerError { status } => {
                Err(ClaimDeliveryError::RetryableUpstream { status })
            }
            RawResponse::ClientError {
                status: 429,
                retry_after,
                body,
            } => Err(parse_pool_shortfall(retry_after.as_deref(), body.as_ref())),
            RawResponse::ClientError { status: 422, .. } => Err(ClaimDeliveryError::Unprocessable),
            RawResponse::ClientError { status: 409, .. } => {
                Err(ClaimDeliveryError::Conflict { status: 409 })
            }
            RawResponse::ClientError {
                status: status @ (401 | 403),
                ..
            } => {
                self.outbox_breaker.trip_for(AUTH_FAILURE_COOLDOWN);
                Err(ClaimDeliveryError::AuthFailed { status })
            }
            RawResponse::ClientError { status, .. } => Err(ClaimDeliveryError::Rejected { status }),
            RawResponse::TransportDown => Err(ClaimDeliveryError::TransportDown),
        }
    }

    pub async fn claim_compute(&self, payload: &Value) -> Option<Value> {
        let value = self
            .send(
                &self.compute_breaker,
                self.http
                    .post(self.base_url.join("v1/claims").ok()?)
                    .json(payload),
                RETRYABLE_CLAIM_ERROR_CODES,
            )
            .await?;
        match validate_claim_decision(payload, &value) {
            ClaimDecisionVerdict::ValidTerminal => Some(value),
            ClaimDecisionVerdict::LegacyPoolBudget => {
                tracing::error!(
                    "upstream proofmesh-points returned legacy REJECTED_POOL_BUDGET on compute claim; refusing to advance settlement cursor"
                );
                None
            }
            ClaimDecisionVerdict::Invalid => {
                tracing::warn!(
                    "points compute claim returned semantically invalid 2xx decision; refusing to advance settlement cursor"
                );
                None
            }
        }
    }

    pub async fn leaderboard(&self) -> Option<Value> {
        {
            let guard = self
                .leaderboard_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((cached_at, ref board)) = *guard {
                if cached_at.elapsed() < LEADERBOARD_CACHE_TTL {
                    return Some(board.clone());
                }
            }
        }
        if !self.read_breaker.available() {
            return None;
        }
        let _refresh_guard = self.leaderboard_refresh.lock().await;
        {
            let guard = self
                .leaderboard_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((cached_at, ref board)) = *guard {
                if cached_at.elapsed() < LEADERBOARD_CACHE_TTL {
                    return Some(board.clone());
                }
            }
        }
        let board = self
            .send(
                &self.read_breaker,
                self.http.get(self.base_url.join("v1/leaderboard").ok()?),
                &[],
            )
            .await?;
        *self
            .leaderboard_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), board.clone()));
        Some(board)
    }

    pub async fn incentive_policy(&self) -> Option<Value> {
        let stale_cached = if let Ok(guard) = self.policy_cache.lock() {
            if let Some((cached_at, ref policy)) = *guard {
                if cached_at.elapsed() < INCENTIVE_POLICY_CACHE_TTL {
                    return Some(policy.clone());
                }
                Some(policy.clone())
            } else {
                None
            }
        } else {
            None
        };
        if !self.read_breaker.available() {
            return stale_cached;
        }
        let Ok(url) = self.base_url.join("v1/incentive-policy-public") else {
            return stale_cached;
        };
        let Some(policy) = self.send(&self.read_breaker, self.http.get(url), &[]).await else {
            return stale_cached;
        };
        let Some(highlights) = policy["highlights"].as_array().map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    Some(serde_json::json!({
                        "badge": entry["badge"].as_str()?,
                        "title": entry["title"].as_str()?,
                        "summary": entry["summary"].as_str()?,
                    }))
                })
                .collect::<Vec<_>>()
        }) else {
            return stale_cached;
        };
        let (Some(headline), Some(lock_window_hours)) = (
            policy["headline"].as_str(),
            policy["lock_window_hours"].as_u64(),
        ) else {
            return stale_cached;
        };
        let sanitized = serde_json::json!({
            "headline": headline,
            "lock_window_hours": lock_window_hours,
            "highlights": highlights,
        });
        if let Ok(mut guard) = self.policy_cache.lock() {
            *guard = Some((Instant::now(), sanitized.clone()));
        }
        Some(sanitized)
    }

    pub async fn quota(&self, member: &str) -> Option<Value> {
        {
            let guard = self.quota_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_at, snapshot)) = guard.get(member) {
                if cached_at.elapsed() < QUOTA_CACHE_TTL {
                    return Some(snapshot.clone());
                }
            }
        }
        if !self.read_breaker.available() {
            return None;
        }
        let mut url = self.base_url.join("v1/members/").ok()?;
        url.path_segments_mut()
            .ok()?
            .pop_if_empty()
            .extend([member, "quota-snapshot"]);
        let snapshot = self
            .send(&self.read_breaker, self.http.get(url), &[])
            .await?;
        let mut guard = self.quota_cache.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_QUOTA_CACHE_ENTRIES && !guard.contains_key(member) {
            guard.retain(|_, (ts, _)| ts.elapsed() < QUOTA_CACHE_TTL);
            if guard.len() >= MAX_QUOTA_CACHE_ENTRIES {
                if let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, (ts, _))| *ts)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest);
                }
            }
        }
        guard.insert(member.to_string(), (Instant::now(), snapshot.clone()));
        Some(snapshot)
    }
}

/// Enrich Season (`proofmesh-points`) rows with live `online` presence and
/// cluster-level totals while advertising on-demand `scope=historical`
/// availability (`historical_available` + `historical_members_total`) without
/// bloating regular S1 polls or overwriting S1 activity fields with all-time
/// totals.
pub fn combine_leaderboards(mut points: Value, native: &Value) -> Value {
    for key in [
        "tasks_total",
        "tasks_merged",
        "models",
        "harnesses",
        "totals",
    ] {
        if let Some(value) = native.get(key) {
            points[key] = value.clone();
        }
    }
    let historical_count = native["members"].as_array().map_or(0, Vec::len);
    if let (Some(members), Some(native_members)) = (
        points["members"].as_array_mut(),
        native["members"].as_array(),
    ) {
        for member in members {
            let matching = native_members.iter().find(|row| {
                let left = member["member"].as_str().map(str::trim);
                let right = row["member"].as_str().map(str::trim);
                matches!((left, right), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b))
            });
            if let (Some(scored), Some(metadata)) =
                (member.as_object_mut(), matching.and_then(Value::as_object))
            {
                if let Some(online) = metadata.get("online") {
                    scored.insert("online".to_string(), online.clone());
                }
            }
        }
    }
    points["historical_available"] = serde_json::json!(true);
    points["historical_members_total"] = serde_json::json!(historical_count);
    points
}

/// Build a compact single-member historical rank & score summary from `native`
/// for `GET /api/leaderboard?scope=historical&member=<login>` so personal
/// account pages never need to download the full all-time member list.
pub fn extract_historical_member(native: &Value, target_member: &str) -> Value {
    let needle = target_member.trim();
    let members = native["members"].as_array();
    let total = members.map_or(0, Vec::len);
    let summary = members.and_then(|rows| {
        rows.iter().enumerate().find_map(|(idx, row)| {
            let name = row["member"].as_str()?.trim();
            if !name.eq_ignore_ascii_case(needle) {
                return None;
            }
            Some(serde_json::json!({
                "rank": idx + 1,
                "member": row["member"],
                "total_score": row["total_score"],
                "share_pct": row["share_pct"],
                "verified_leaves": row["verified_leaves"],
                "accepted_decompositions": row["accepted_decompositions"],
                "assisted_handoffs": row["assisted_handoffs"],
            }))
        })
    });
    serde_json::json!({
        "scoring_source": "legacy",
        "tasks_total": native.get("tasks_total").cloned().unwrap_or_else(|| serde_json::json!(0)),
        "tasks_merged": native.get("tasks_merged").cloned().unwrap_or_else(|| serde_json::json!(0)),
        "historical_members_total": total,
        "member_summary": summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn combine_leaderboards_keeps_payload_compact_and_preserves_season_activity_boundary() {
        let points = serde_json::json!({
            "tasks_total": 0,
            "tasks_merged": 0,
            "members": [{
                "member": "Ada",
                "total_score": 15.36,
                "impact_score": 15.36,
                "effort_score": 0.0,
                "solve_score": 15.36,
                "compute_score": 0.0,
                "verified_leaves": 2,
                "accepted_decompositions": 1,
                "share_pct": 100.0,
                "online": false,
                "models": [],
                "harnesses": [],
                "verified_lines": 0,
                "verify_calls": 0,
                "compile_seconds": 0.0,
                "self_reported_input_tokens": 0,
                "self_reported_output_tokens": 0,
                "assisted_handoffs": 0,
                "useful_replan_triggers": 0,
                "sessions": 0,
                "active_minutes": 0.0,
                "active_seconds": 0.0,
                "research_events": 0,
                "research_self_reported_tokens": 0,
                "self_reported_tokens": 0
            }],
            "models": [],
            "harnesses": [],
            "scoring_formula": "Dynamic Pool & Incentive Engine",
            "leaderboard_markdown": "### ProofMesh leaderboard\n\n    Ada | 15.36 pts",
            "scoring_source": "proofmesh-points",
            "reward_highlights": []
        });
        let native = serde_json::json!({
            "tasks_total": 120,
            "tasks_merged": 45,
            "members": [
                {
                    "member": "Grace",
                    "total_score": 420.0,
                    "share_pct": 80.0,
                    "verified_leaves": 60,
                    "accepted_decompositions": 12,
                    "assisted_handoffs": 8,
                    "online": true,
                    "active_minutes": 512.5,
                    "self_reported_tokens": 60000
                },
                {
                    "member": "ada",
                    "total_score": 105.0,
                    "share_pct": 20.0,
                    "verified_leaves": 18,
                    "accepted_decompositions": 4,
                    "assisted_handoffs": 5,
                    "online": true,
                    "active_minutes": 145.25,
                    "self_reported_tokens": 15000
                }
            ],
            "models": [{"model_id": "gpt-6.3-astra", "verified_leaves": 60}],
            "harnesses": [{"harness": "codex", "verified_leaves": 60}],
            "scoring_formula": "legacy formula",
            "leaderboard_markdown": "### ProofMesh leaderboard\n\n    Grace | 420.00 pts"
        });

        let combined = combine_leaderboards(points, &native);
        assert_eq!(combined["tasks_total"], 120);
        assert_eq!(combined["tasks_merged"], 45);
        assert_eq!(combined["historical_available"], true);
        assert_eq!(combined["historical_members_total"], 2);
        assert!(combined.get("historical_leaderboard").is_none());

        let ada = &combined["members"][0];
        assert_eq!(ada["total_score"], 15.36);
        assert_eq!(ada["online"], true);
        // All-time activity totals must NOT overwrite S1 season zeroes:
        assert_eq!(ada["active_minutes"], 0.0);
        assert_eq!(ada["assisted_handoffs"], 0);
        assert_eq!(ada["self_reported_tokens"], 0);

        let single = extract_historical_member(&native, " ADA ");
        assert_eq!(single["historical_members_total"], 2);
        assert_eq!(single["member_summary"]["rank"], 2);
        assert_eq!(single["member_summary"]["total_score"], 105.0);
        assert_eq!(single["member_summary"]["verified_leaves"], 18);

        let missing = extract_historical_member(&native, "nobody");
        assert!(missing["member_summary"].is_null());
    }

    #[tokio::test]
    async fn points_client_authenticates_and_opens_circuit_after_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            let headers = String::from_utf8(request).unwrap();
            assert!(headers.starts_with("GET /v1/leaderboard "));
            assert!(headers.contains("authorization: Bearer test-token"));
            stream
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
        });
        assert!(client.leaderboard().await.is_none());
        assert!(!client.available());
        assert!(client.leaderboard().await.is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn points_client_caches_incentive_policy_within_ttl() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            let body = br#"{"headline":"S1","lock_window_hours":3,"highlights":[{"badge":"B","title":"T","summary":"S","internal":1}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(80), listener.accept())
                    .await
                    .is_err()
            );
        });
        let first = client.incentive_policy().await.expect("first policy");
        let second = client
            .incentive_policy()
            .await
            .expect("cached second policy");
        assert_eq!(first, second);
        assert_eq!(first["headline"], "S1");
        assert!(first["highlights"][0].get("internal").is_none());
        server.await.unwrap();
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
        let mut buf = Vec::new();
        while !buf.ends_with(b"\r\n\r\n") {
            buf.push(stream.read_u8().await.unwrap());
        }
        let headers = String::from_utf8(buf).unwrap();
        let content_len = headers
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let mut body = vec![0u8; content_len];
        if content_len > 0 {
            stream.read_exact(&mut body).await.unwrap();
        }
        (headers, body)
    }

    async fn write_http_response(
        stream: &mut tokio::net::TcpStream,
        status: &str,
        extra_headers: &str,
        body: &[u8],
    ) {
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
    }

    #[tokio::test]
    async fn domain_breakers_isolate_read_outbox_and_compute() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();

        let server = tokio::spawn(async move {
            // 1. Outbox claim gets 503 -> trips outbox_breaker only.
            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("POST /v1/claims "));
            write_http_response(&mut s, "503 Service Unavailable", "", b"").await;

            // 2. Read endpoints + compute claim must STILL reach the server!
            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("POST /v1/quotes "));
            write_http_response(&mut s, "200 OK", "", br#"{"user_id":"ada","quotes":[]}"#).await;

            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("GET /v1/leaderboard "));
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"scoring_source":"proofmesh-points"}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("GET /v1/incentive-policy-public "));
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"headline":"S1","lock_window_hours":3,"highlights":[]}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("GET /v1/members/ada/quota-snapshot "));
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"user_id":"ada","extra_leases":1}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("POST /v1/claims "));
            write_http_response(&mut s, "200 OK", "", br#"{"idempotency_key":"comp-1","user_id":"ada","granted":true,"decision_code":"GRANTED_REALTIME","awarded_score":1.87,"ledger_event_id":"led_c1"}"#).await;

            // 3. Trip compute_breaker via 503; read_breaker must still work!
            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("POST /v1/claims "));
            write_http_response(&mut s, "503 Service Unavailable", "", b"").await;

            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("GET /v1/members/bob/quota-snapshot "));
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"user_id":"bob","extra_leases":2}"#,
            )
            .await;
        });

        assert_eq!(
            client
                .try_claim(&serde_json::json!({"idempotency_key": "k1"}))
                .await,
            Err(ClaimDeliveryError::TransportDown)
        );
        assert!(!client.outbox_available());
        assert!(client
            .quotes(&serde_json::json!({"user_id": "ada"}))
            .await
            .is_some());
        assert!(client.leaderboard().await.is_some());
        assert!(client.incentive_policy().await.is_some());
        assert!(client.quota("ada").await.is_some());
        assert!(client
            .claim_compute(&serde_json::json!({"idempotency_key": "comp-1", "user_id": "ada", "claim_type": "VERIFIER_UPTIME_30M"}))
            .await
            .is_some());

        // Trip compute_breaker and verify read_breaker remains unaffected (uncached member hits network).
        assert!(client
            .claim_compute(&serde_json::json!({"idempotency_key": "comp-1", "user_id": "ada", "claim_type": "VERIFIER_UPTIME_30M"}))
            .await
            .is_none());
        assert!(client.quota("bob").await.is_some());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn half_open_probe_422_and_429_clear_breaker_cleanly() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();

        let server = tokio::spawn(async move {
            // Read breaker: 503 trips -> half-open probe gets 422 -> next call gets 200.
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "503 Service Unavailable", "", b"").await;

            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "422 Unprocessable Entity",
                "",
                br#"{"detail":"bad"}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"scoring_source":"proofmesh-points"}"#,
            )
            .await;

            // Outbox breaker: 503 trips -> half-open probe gets 429 -> next call gets 200.
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "503 Service Unavailable", "", b"").await;

            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "429 Too Many Requests",
                "Retry-After: 20\r\n",
                br#"{"detail":{"code":"RETRYABLE_POOL_SHORTFALL","retry_after_secs":20,"scope":"unquoted_only"}}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"idempotency_key":"k2","user_id":"ada","granted":true,"decision_code":"GRANTED_REALTIME","awarded_score":4.37,"ledger_event_id":"led_k2"}"#,
            )
            .await;
        });

        assert!(client.leaderboard().await.is_none());
        assert!(!client.available());
        client.expire_breakers_for_test();
        assert!(client.leaderboard().await.is_none());
        assert!(
            client.available(),
            "422 half-open probe must clear read_breaker immediately"
        );
        assert!(client.leaderboard().await.is_some());

        assert_eq!(
            client
                .try_claim(&serde_json::json!({"idempotency_key": "k1"}))
                .await,
            Err(ClaimDeliveryError::TransportDown)
        );
        assert!(!client.outbox_available());
        client.expire_breakers_for_test();
        assert_eq!(
            client
                .try_claim(&serde_json::json!({"idempotency_key": "k1"}))
                .await,
            Err(ClaimDeliveryError::PoolShortfall {
                retry_after_secs: 20,
                scope: ShortfallScope::UnquotedOnly,
            })
        );
        assert!(
            client.outbox_available(),
            "429 half-open probe must clear outbox_breaker immediately"
        );
        assert!(client
            .try_claim(&serde_json::json!({"idempotency_key": "k2"}))
            .await
            .is_ok());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn incentive_policy_serves_fresh_and_stale_cache_when_read_breaker_is_open() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();

        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("GET /v1/incentive-policy-public "));
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"headline":"S1","lock_window_hours":3,"highlights":[]}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("GET /v1/leaderboard "));
            write_http_response(&mut s, "503 Service Unavailable", "", b"").await;

            // Neither cached read should hit the server while read_breaker is open.
            assert!(
                tokio::time::timeout(Duration::from_millis(80), listener.accept())
                    .await
                    .is_err()
            );
        });

        let cached = client.incentive_policy().await.expect("initial policy");
        assert!(client.leaderboard().await.is_none());
        assert!(!client.available());

        // Fresh cache must still be returned while read_breaker is open.
        let fresh = client
            .incentive_policy()
            .await
            .expect("fresh cached policy while breaker is open");
        assert_eq!(fresh, cached);

        // Expired cache must still fall back to stale policy while read_breaker is open.
        client.expire_policy_cache_for_test();
        let stale = client
            .incentive_policy()
            .await
            .expect("stale cached policy while breaker is open");
        assert_eq!(stale, cached);
        server.await.unwrap();
    }

    struct FakePointsRepo {
        queue: Mutex<std::collections::VecDeque<pm_data::PendingPointsClaim>>,
        completed: Mutex<Vec<i64>>,
        parked: Mutex<Vec<(i64, i32)>>,
        deferred: Mutex<Vec<(i64, i32, u64)>>,
        fail_defer_event_ids: Mutex<std::collections::HashSet<i64>>,
    }

    impl FakePointsRepo {
        fn with_claims(claims: Vec<pm_data::PendingPointsClaim>) -> Self {
            Self {
                queue: Mutex::new(claims.into()),
                completed: Mutex::new(Vec::new()),
                parked: Mutex::new(Vec::new()),
                deferred: Mutex::new(Vec::new()),
                fail_defer_event_ids: Mutex::new(std::collections::HashSet::new()),
            }
        }

        fn fail_defer_for(&self, event_id: i64) {
            self.fail_defer_event_ids.lock().unwrap().insert(event_id);
        }
    }

    #[async_trait::async_trait]
    impl pm_data::RuntimeSettingsRepository for FakePointsRepo {
        async fn read_runtime_setting(
            &self,
            _name: &str,
        ) -> Result<Option<pm_domain::RuntimeSettingRecord>, DataError> {
            Ok(None)
        }

        async fn read_runtime_settings(
            &self,
            _names: &[&str],
        ) -> Result<std::collections::BTreeMap<String, pm_domain::RuntimeSettingRecord>, DataError>
        {
            Ok(std::collections::BTreeMap::new())
        }

        async fn save_runtime_setting_cas(
            &self,
            name: &str,
            expected_version: i64,
            value_json: &str,
        ) -> Result<pm_domain::RuntimeSettingRecord, DataError> {
            Ok(pm_domain::RuntimeSettingRecord {
                name: name.into(),
                value_json: value_json.into(),
                version: expected_version + 1,
            })
        }
    }

    #[async_trait::async_trait]
    impl PointsRepository for FakePointsRepo {
        async fn points_runtime_setting(
            &self,
        ) -> Result<Option<pm_domain::RuntimeSettingRecord>, DataError> {
            Ok(None)
        }

        async fn point_quote_targets(
            &self,
            _keys: &[(String, String)],
            _now: f64,
        ) -> Result<Vec<Value>, DataError> {
            Ok(Vec::new())
        }

        async fn point_confirmed_lease_quote_target(
            &self,
            _task_id: &str,
            _node_id: &str,
            _lease_epoch: i32,
            _member_id: &str,
            _now: f64,
        ) -> Result<Option<pm_data::PointConfirmedLeaseQuoteTarget>, DataError> {
            Ok(None)
        }

        async fn points_proof_reward(
            &self,
            _node: &str,
            _version: i32,
            _member: &str,
        ) -> Result<Option<Value>, DataError> {
            Ok(None)
        }

        async fn next_points_claim(
            &self,
        ) -> Result<Option<pm_data::PendingPointsClaim>, DataError> {
            Ok(self.queue.lock().unwrap().pop_front())
        }

        async fn park_rejected_points_claim(
            &self,
            event_id: i64,
            attempts: i32,
        ) -> Result<(), DataError> {
            self.parked.lock().unwrap().push((event_id, attempts));
            Ok(())
        }

        async fn complete_points_claim(
            &self,
            event_id: i64,
            _decision: &Value,
        ) -> Result<(), DataError> {
            self.completed.lock().unwrap().push(event_id);
            Ok(())
        }

        async fn defer_points_claim(
            &self,
            event_id: i64,
            attempts: i32,
            retry_after_secs: u64,
        ) -> Result<(), DataError> {
            if self
                .fail_defer_event_ids
                .lock()
                .unwrap()
                .contains(&event_id)
            {
                return Err(DataError::Unavailable("simulated defer db error".into()));
            }
            self.deferred
                .lock()
                .unwrap()
                .push((event_id, attempts, retry_after_secs));
            Ok(())
        }

        async fn points_settlement_cursor(
            &self,
            _window_start: &str,
            _roster_sha256: &str,
        ) -> Result<usize, DataError> {
            Ok(0)
        }

        async fn advance_points_settlement_cursor(
            &self,
            _window_start: &str,
            _roster_sha256: &str,
            _next_worker: usize,
        ) -> Result<(), DataError> {
            Ok(())
        }
    }

    fn pending_claim(event_id: i64, attempts: i32, key: &str) -> pm_data::PendingPointsClaim {
        pm_data::PendingPointsClaim {
            event_id,
            attempts,
            payload: serde_json::json!({
                "idempotency_key": key,
                "user_id": "ada",
                "member_login": "ada",
                "claim_type": "PROOF_SOLVED",
                "target_key": "node2:1:t1:n",
            }),
        }
    }

    #[tokio::test]
    async fn flush_claims_defers_429_unquoted_shortfall_without_tripping_breakers_and_continues_batch(
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();
        let repo = Arc::new(FakePointsRepo::with_claims(vec![
            pending_claim(1, 2, "k1"),
            pending_claim(2, 1, "k2"),
        ]));
        let runtime = PointsRuntime::new(repo.clone(), ScoringMode::Microservice, Some(client));

        let server = tokio::spawn(async move {
            // Claim 1 -> 429 RETRYABLE_POOL_SHORTFALL (unquoted_only)
            let (mut s, _) = listener.accept().await.unwrap();
            let (h, body) = read_http_request(&mut s).await;
            assert!(h.starts_with("POST /v1/claims "));
            let json_body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json_body["idempotency_key"], "k1");
            write_http_response(
                &mut s,
                "429 Too Many Requests",
                "Retry-After: 45\r\n",
                br#"{"detail":{"code":"RETRYABLE_POOL_SHORTFALL","retry_after_secs":45,"scope":"unquoted_only"}}"#,
            )
            .await;

            // Claim 2 -> delivered in the SAME flush_claims() tick!
            let (mut s, _) = listener.accept().await.unwrap();
            let (h, body) = read_http_request(&mut s).await;
            assert!(h.starts_with("POST /v1/claims "));
            let json_body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json_body["idempotency_key"], "k2");
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"idempotency_key":"k2","user_id":"ada","granted":true,"decision_code":"GRANTED_LOCKED_QUOTE","awarded_score":5.0,"ledger_event_id":"led_k2","matched_quote_id":"qt_k2"}"#,
            )
            .await;

            // Verify read_breaker and compute_breaker remain untouched.
            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("POST /v1/quotes "));
            write_http_response(&mut s, "200 OK", "", br#"{"user_id":"ada","quotes":[]}"#).await;

            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("GET /v1/leaderboard "));
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"scoring_source":"proofmesh-points"}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("GET /v1/incentive-policy-public "));
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"headline":"S1","lock_window_hours":3,"highlights":[]}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("GET /v1/members/ada/quota-snapshot "));
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"user_id":"ada","extra_leases":2}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_http_request(&mut s).await;
            assert!(h.starts_with("POST /v1/claims "));
            write_http_response(&mut s, "200 OK", "", br#"{"idempotency_key":"comp-1","user_id":"ada","granted":true,"decision_code":"GRANTED_REALTIME","awarded_score":1.87,"ledger_event_id":"led_c1"}"#).await;
        });

        runtime.flush_claims().await.unwrap();
        assert_eq!(*repo.deferred.lock().unwrap(), vec![(1, 2, 45)]);
        assert_eq!(*repo.completed.lock().unwrap(), vec![2]);

        let client = runtime.client().unwrap();
        assert!(client.outbox_available());
        assert!(client.available());
        assert!(client
            .quotes(&serde_json::json!({"user_id": "ada"}))
            .await
            .is_some());
        assert!(client.leaderboard().await.is_some());
        assert!(client.incentive_policy().await.is_some());
        assert!(client.quota("ada").await.is_some());
        assert!(client
            .claim_compute(&serde_json::json!({"idempotency_key": "comp-1", "user_id": "ada", "claim_type": "VERIFIER_UPTIME_30M"}))
            .await
            .is_some());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn flush_claims_breaks_tick_on_429_pool_exhausted_without_tripping_breakers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();
        let repo = Arc::new(FakePointsRepo::with_claims(vec![
            pending_claim(10, 1, "k10"),
            pending_claim(11, 1, "k11"),
        ]));
        let runtime = PointsRuntime::new(repo.clone(), ScoringMode::Microservice, Some(client));

        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "429 Too Many Requests",
                "",
                br#"{"detail":{"code":"RETRYABLE_POOL_SHORTFALL","retry_after_secs":60,"scope":"pool_exhausted"}}"#,
            )
            .await;

            // Second claim must NOT be attempted during the same tick.
            assert!(
                tokio::time::timeout(Duration::from_millis(80), listener.accept())
                    .await
                    .is_err()
            );
        });

        runtime.flush_claims().await.unwrap();
        assert_eq!(*repo.deferred.lock().unwrap(), vec![(10, 1, 60)]);
        assert!(repo.completed.lock().unwrap().is_empty());
        assert_eq!(repo.queue.lock().unwrap().len(), 1);
        assert!(runtime.client().unwrap().outbox_available());
        assert!(runtime.client().unwrap().available());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn flush_claims_continues_batch_after_409_conflict_and_caps_unquoted_shortfalls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();
        let repo = Arc::new(FakePointsRepo::with_claims(vec![
            pending_claim(1, 1, "k1"),
            pending_claim(2, 1, "k2"),
            pending_claim(3, 1, "k3"),
            pending_claim(4, 1, "k4"),
            pending_claim(5, 1, "k5"),
            pending_claim(6, 1, "k6"),
            pending_claim(7, 1, "k7"),
        ]));
        let runtime = PointsRuntime::new(repo.clone(), ScoringMode::Microservice, Some(client));

        let server = tokio::spawn(async move {
            // Claim 1 -> 409 conflict (must continue!)
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "409 Conflict", "", br#"{"detail":"conflict"}"#).await;

            // Claim 2 -> 200 OK
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"idempotency_key":"k2","user_id":"ada","granted":true,"decision_code":"GRANTED_REALTIME","awarded_score":4.37,"ledger_event_id":"led_k2"}"#,
            )
            .await;

            // Claims 3..=6 -> 4 unquoted shortfalls (hits cap of 4 per tick; claim 7 stays queued)
            for _ in 0..4 {
                let (mut s, _) = listener.accept().await.unwrap();
                let _ = read_http_request(&mut s).await;
                write_http_response(&mut s, "429 Too Many Requests", "", br#"{"detail":{"code":"RETRYABLE_POOL_SHORTFALL","scope":"unquoted_only","retry_after_secs":30}}"#).await;
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(80), listener.accept())
                    .await
                    .is_err()
            );
        });

        runtime.flush_claims().await.unwrap();
        assert_eq!(*repo.completed.lock().unwrap(), vec![2]);
        assert_eq!(
            *repo.deferred.lock().unwrap(),
            vec![(1, 1, 300), (3, 1, 30), (4, 1, 30), (5, 1, 30), (6, 1, 30)]
        );
        assert_eq!(repo.queue.lock().unwrap().len(), 1);
        assert!(runtime.client().unwrap().outbox_available());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn flush_claims_skips_malformed_2xx_and_retryable_503_and_stops_on_401() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();
        let repo = Arc::new(FakePointsRepo::with_claims(vec![
            pending_claim(1, 1, "k1"),
            pending_claim(2, 1, "k2"),
            pending_claim(3, 1, "k3"),
            pending_claim(4, 1, "k4"),
            pending_claim(5, 1, "k5"),
        ]));
        let runtime = PointsRuntime::new(repo.clone(), ScoringMode::Microservice, Some(client));

        let server = tokio::spawn(async move {
            // Claim 1 -> 200 OK with non-JSON body (must skip, not trip breaker)
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "200 OK", "", b"not-json").await;

            // Claim 2 -> 503 retryable clock skew (must skip to claim 3, not break whole tick!)
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "503 Service Unavailable",
                "",
                br#"{"detail":{"code":"RETRYABLE_CLOCK_SKEW","retryable":true}}"#,
            )
            .await;

            // Claim 3 -> 200 OK valid award (MUST still settle in the SAME tick!)
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"idempotency_key":"k3","user_id":"ada","granted":true,"decision_code":"GRANTED_REALTIME","awarded_score":3.39,"ledger_event_id":"led_k3"}"#,
            )
            .await;

            // Claim 4 -> 401 Unauthorized (must stop current tick so claim 5 is NOT sent!)
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "401 Unauthorized", "", br#"{"detail":"bad token"}"#).await;

            assert!(
                tokio::time::timeout(Duration::from_millis(80), listener.accept())
                    .await
                    .is_err(),
                "401 Unauthorized must stop the current outbox tick instead of hammering claim 5"
            );
        });

        runtime.flush_claims().await.unwrap();
        assert_eq!(
            *repo.completed.lock().unwrap(),
            vec![3],
            "claim 3 must settle in the same tick after malformed 2xx and retryable 503"
        );
        assert_eq!(
            repo.queue.lock().unwrap().len(),
            1,
            "claim 5 stays queued after 401"
        );
        assert!(
            !runtime.client().unwrap().outbox_available(),
            "401 triggers outbox auth cooldown"
        );
        assert!(
            runtime.client().unwrap().available(),
            "401 on outbox does not trip read_breaker"
        );
        let mut rendered = String::new();
        runtime.outbox_metrics().append_metrics(&mut rendered);
        assert!(
            rendered.contains(
                "proofmesh_rust_points_outbox_anomalies_total{kind=\"malformed_2xx\"} 1\n"
            ),
            "malformed 2xx must increment malformed_2xx counter: {rendered}"
        );
        assert!(
            rendered
                .contains("proofmesh_rust_points_outbox_anomalies_total{kind=\"auth_failed\"} 1\n"),
            "401 auth failure must increment auth_failed counter: {rendered}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn flush_claims_validates_2xx_defers_legacy_pool_budget_cools_401_and_stops_unknown_429()
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();
        let repo = Arc::new(FakePointsRepo::with_claims(vec![
            pending_claim(1, 1, "k1"),
            pending_claim(2, 1, "k2"),
            pending_claim(3, 1, "k3"),
            pending_claim(4, 1, "k4"),
        ]));
        let runtime = PointsRuntime::new(repo.clone(), ScoringMode::Microservice, Some(client));

        let server = tokio::spawn(async move {
            // Claim 1 -> semantically invalid 200 (missing decision_code / awarded_score / ledger_event_id)
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"idempotency_key":"k1","granted":true}"#,
            )
            .await;

            // Claim 2 -> legacy Points 200 REJECTED_POOL_BUDGET (must defer 300s, NOT permanently complete!)
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"idempotency_key":"k2","user_id":"ada","granted":false,"decision_code":"REJECTED_POOL_BUDGET","awarded_score":0.0}"#,
            )
            .await;

            // Claim 3 -> unrecognized 429 (empty body, not structured RETRYABLE_POOL_SHORTFALL) -> conservative stop!
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "429 Too Many Requests", "", b"{}").await;

            // Claim 4 must NOT be sent in the same tick after unrecognized 429!
            assert!(
                tokio::time::timeout(Duration::from_millis(80), listener.accept())
                    .await
                    .is_err(),
                "unrecognized 429 must conservatively stop the tick"
            );
        });

        runtime.flush_claims().await.unwrap();
        assert!(
            repo.completed.lock().unwrap().is_empty(),
            "invalid 2xx and legacy REJECTED_POOL_BUDGET must NEVER call complete_points_claim"
        );
        assert_eq!(
            *repo.deferred.lock().unwrap(),
            vec![(2, 1, 300), (3, 1, 30)],
            "legacy REJECTED_POOL_BUDGET must defer 300s and unrecognized 429 must defer & stop"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn retryable_503_codes_are_narrowly_allowlisted_and_401_trips_outbox_cooldown() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();

        let server = tokio::spawn(async move {
            // 1. /v1/quotes -> QUOTE_EXPIRED_DURING_PROMOTION (retryable race, no blind retry!)
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "503 Service Unavailable",
                "",
                br#"{"detail":{"code":"QUOTE_EXPIRED_DURING_PROMOTION","retryable":true,"message":"retry"}}"#,
            )
            .await;

            // 2. /v1/quotes -> QUOTE_EXPIRED_DURING_RENEWAL (retryable race, keeps read_breaker healthy)
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "503 Service Unavailable",
                "",
                br#"{"detail":{"code":"QUOTE_EXPIRED_DURING_RENEWAL","retryable":true,"message":"retry"}}"#,
            )
            .await;

            // 3. /v1/quotes -> unknown 503 with retryable:true MUST trip read_breaker!
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "503 Service Unavailable",
                "",
                br#"{"detail":{"code":"UNEXPECTED_5XX","retryable":true,"message":"no"}}"#,
            )
            .await;

            // 4. /v1/claims -> RETRYABLE_CLOCK_SKEW keeps outbox_breaker healthy
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "503 Service Unavailable",
                "",
                br#"{"detail":{"code":"RETRYABLE_CLOCK_SKEW","retryable":true}}"#,
            )
            .await;

            // 5. /v1/claims -> quote-only 503 code on claims MUST trip outbox_breaker!
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "503 Service Unavailable",
                "",
                br#"{"detail":{"code":"QUOTE_EXPIRED_DURING_PROMOTION","retryable":true}}"#,
            )
            .await;

            // 6. /v1/claims -> 401 Unauthorized after breaker reset enters outbox cooldown
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "401 Unauthorized", "", br#"{"detail":"bad token"}"#).await;
        });

        let payload = serde_json::json!({"user_id":"Ada","targets":[]});
        assert_eq!(
            client.try_quotes(&payload).await,
            Err(QuoteRequestError::RetryableRace { status: 503 }),
            "QUOTE_EXPIRED_DURING_PROMOTION must surface RetryableRace without blind retry"
        );
        assert!(
            client.available(),
            "known quote promotion race 503 must keep read_breaker healthy"
        );
        assert_eq!(
            client.try_quotes(&payload).await,
            Err(QuoteRequestError::RetryableRace { status: 503 }),
            "QUOTE_EXPIRED_DURING_RENEWAL must surface RetryableRace without blind retry"
        );
        assert!(
            client.available(),
            "known quote renewal race 503 must keep read_breaker healthy"
        );
        assert_eq!(
            client.try_quotes(&payload).await,
            Err(QuoteRequestError::Failed),
            "unknown 503 code even with retryable:true must fail closed"
        );
        assert!(
            !client.available(),
            "unknown 503 on /v1/quotes must trip read_breaker"
        );
        client.expire_breakers_for_test();

        assert_eq!(
            client
                .try_claim(&serde_json::json!({"idempotency_key":"k-skew"}))
                .await,
            Err(ClaimDeliveryError::RetryableUpstream { status: 503 }),
            "RETRYABLE_CLOCK_SKEW must be classified as RetryableUpstream"
        );
        assert!(
            client.outbox_available(),
            "RETRYABLE_CLOCK_SKEW must keep outbox_breaker healthy"
        );
        assert_eq!(
            client
                .try_claim(&serde_json::json!({"idempotency_key":"k-wrong-503"}))
                .await,
            Err(ClaimDeliveryError::TransportDown),
            "non-claim 503 code must NOT be treated as retryable claim business error"
        );
        assert!(
            !client.outbox_available(),
            "non-allowlisted 503 on /v1/claims must trip outbox_breaker"
        );
        client.expire_breakers_for_test();

        let err = client
            .try_claim(&serde_json::json!({"idempotency_key":"k"}))
            .await;
        assert_eq!(err, Err(ClaimDeliveryError::AuthFailed { status: 401 }));
        assert!(
            !client.outbox_available(),
            "401 must enter outbox cooldown instead of 250ms spam"
        );
        assert!(
            client.available(),
            "401 on outbox must NOT trip read_breaker"
        );
        // M-07 semantic contract checks: mismatched user_id, invalid claim_type, reversal contract, or non-zero denied payload fail closed.
        let req = serde_json::json!({
            "idempotency_key": "k-user",
            "user_id": "ada",
            "claim_type": "PROOF_SOLVED"
        });
        assert_eq!(
            validate_claim_decision(
                &req,
                &serde_json::json!({
                    "idempotency_key": "k-user",
                    "user_id": "other-user",
                    "granted": true,
                    "decision_code": "GRANTED_REALTIME",
                    "awarded_score": 3.39,
                    "ledger_event_id": "led_1"
                })
            ),
            ClaimDecisionVerdict::Invalid
        );
        assert_eq!(
            validate_claim_decision(
                &req,
                &serde_json::json!({
                    "idempotency_key": "k-user",
                    "user_id": "ada",
                    "granted": false,
                    "decision_code": "REJECTED_ZERO_AWARD",
                    "awarded_score": 1.25
                })
            ),
            ClaimDecisionVerdict::Invalid
        );
        assert_eq!(
            validate_claim_decision(
                &req,
                &serde_json::json!({
                    "idempotency_key": "k-user",
                    "user_id": "ada",
                    "granted": false,
                    "decision_code": "REJECTED_ZERO_AWARD",
                    "awarded_score": 0.0,
                    "ledger_event_id": "unexpected_ledger"
                })
            ),
            ClaimDecisionVerdict::Invalid
        );
        assert_eq!(
            validate_claim_decision(
                &req,
                &serde_json::json!({
                    "idempotency_key": "k-user",
                    "user_id": "ada",
                    "granted": false,
                    "decision_code": "REJECTED_ZERO_AWARD",
                    "awarded_score": 0.0,
                    "ledger_event_id": null
                })
            ),
            ClaimDecisionVerdict::ValidTerminal
        );
        let decomp_req = serde_json::json!({
            "idempotency_key": "k-decomp",
            "user_id": "ada",
            "claim_type": "DECOMP_ACCEPTED"
        });
        assert_eq!(
            validate_claim_decision(
                &decomp_req,
                &serde_json::json!({
                    "idempotency_key": "k-decomp",
                    "user_id": "ada",
                    "granted": false,
                    "decision_code": "REJECTED_INELIGIBLE_DECOMPOSITION",
                    "awarded_score": 0.0,
                    "ledger_event_id": null
                })
            ),
            ClaimDecisionVerdict::ValidTerminal
        );
        assert_eq!(
            validate_claim_decision(
                &req,
                &serde_json::json!({
                    "idempotency_key": "k-user",
                    "user_id": "ada",
                    "granted": false,
                    "decision_code": "REJECTED_INELIGIBLE_DECOMPOSITION",
                    "awarded_score": 0.0,
                    "ledger_event_id": null
                })
            ),
            ClaimDecisionVerdict::Invalid
        );
        let reversal_req = serde_json::json!({
            "idempotency_key": "k-rev",
            "claim_type": "REVERSAL"
        });
        assert_eq!(
            validate_claim_decision(
                &reversal_req,
                &serde_json::json!({
                    "idempotency_key": "k-rev",
                    "user_id": "ada",
                    "granted": true,
                    "decision_code": "REVERSED",
                    "awarded_score": -5.0,
                    "ledger_event_id": "led_rev"
                })
            ),
            ClaimDecisionVerdict::ValidTerminal
        );
        assert_eq!(
            validate_claim_decision(
                &reversal_req,
                &serde_json::json!({
                    "idempotency_key": "k-rev",
                    "user_id": "ada",
                    "granted": true,
                    "decision_code": "REVERSED",
                    "awarded_score": 5.0,
                    "ledger_event_id": "led_rev"
                })
            ),
            ClaimDecisionVerdict::Invalid
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn abnormal_200_claim_decision_matrix_blocks_outbox_completion_and_compute_cursor() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();

        let outbox_claims = vec![
            pending_claim(101, 1, "k-neg"),
            pending_claim(102, 1, "k-contra-false"),
            pending_claim(103, 1, "k-contra-true"),
            pending_claim(104, 1, "k-missing-quote"),
            pending_claim(105, 1, "k-unknown-rej"),
            pending_claim(106, 1, "k-shortfall-200"),
            pending_claim(107, 1, "k-subcent"),
            pending_claim(108, 1, "k-wrong-type-rej"),
            pending_claim(109, 1, "k-valid-locked"),
            pending_claim(110, 1, "k-valid-fallback"),
        ];
        let repo = Arc::new(FakePointsRepo::with_claims(outbox_claims));
        let runtime = PointsRuntime::new(repo.clone(), ScoringMode::Microservice, Some(client));

        let outbox_responses: Vec<Value> = vec![
            // 101: negative award on normal claim
            serde_json::json!({"idempotency_key":"k-neg","user_id":"ada","granted":true,"decision_code":"GRANTED_REALTIME","awarded_score":-1.0,"ledger_event_id":"led_101"}),
            // 102: contradictory granted=false with GRANTED_REALTIME
            serde_json::json!({"idempotency_key":"k-contra-false","user_id":"ada","granted":false,"decision_code":"GRANTED_REALTIME","awarded_score":0.0,"ledger_event_id":null}),
            // 103: contradictory granted=true with REJECTED_ZERO_AWARD and negative score
            serde_json::json!({"idempotency_key":"k-contra-true","user_id":"ada","granted":true,"decision_code":"REJECTED_ZERO_AWARD","awarded_score":-1.0,"ledger_event_id":"led_103"}),
            // 104: GRANTED_LOCKED_QUOTE missing matched_quote_id
            serde_json::json!({"idempotency_key":"k-missing-quote","user_id":"ada","granted":true,"decision_code":"GRANTED_LOCKED_QUOTE","awarded_score":5.0,"ledger_event_id":"led_104","matched_quote_id":null}),
            // 105: unknown rejection code
            serde_json::json!({"idempotency_key":"k-unknown-rej","user_id":"ada","granted":false,"decision_code":"REJECTED_MYSTERY","awarded_score":0.0,"ledger_event_id":null}),
            // 106: RETRYABLE_POOL_SHORTFALL smuggled into HTTP 200
            serde_json::json!({"idempotency_key":"k-shortfall-200","user_id":"ada","granted":false,"decision_code":"RETRYABLE_POOL_SHORTFALL","awarded_score":0.0,"ledger_event_id":null}),
            // 107: non-cent-scale awarded_score
            serde_json::json!({"idempotency_key":"k-subcent","user_id":"ada","granted":true,"decision_code":"GRANTED_REALTIME","awarded_score":1.234,"ledger_event_id":"led_107"}),
            // 108: compute-only rejection code returned for PROOF_SOLVED
            serde_json::json!({"idempotency_key":"k-wrong-type-rej","user_id":"ada","granted":false,"decision_code":"REJECTED_ENV_FAULT_IN_WINDOW","awarded_score":0.0,"ledger_event_id":null}),
            // 109: valid GRANTED_LOCKED_QUOTE with matched_quote_id
            serde_json::json!({"idempotency_key":"k-valid-locked","user_id":"ada","granted":true,"decision_code":"GRANTED_LOCKED_QUOTE","awarded_score":5.25,"ledger_event_id":"led_109","matched_quote_id":"qt_109"}),
            // 110: valid GRANTED_LEGACY_FALLBACK
            serde_json::json!({"idempotency_key":"k-valid-fallback","user_id":"ada","granted":true,"decision_code":"GRANTED_LEGACY_FALLBACK","awarded_score":2.50,"ledger_event_id":"led_110","matched_quote_id":null}),
        ];

        let compute_responses: Vec<Value> = vec![
            // Legacy REJECTED_POOL_BUDGET on compute must return None so cursor never advances!
            serde_json::json!({"idempotency_key":"comp-budget","user_id":"ada","granted":false,"decision_code":"REJECTED_POOL_BUDGET","awarded_score":0.0,"ledger_event_id":null}),
            // Negative award on compute
            serde_json::json!({"idempotency_key":"comp-neg","user_id":"ada","granted":true,"decision_code":"GRANTED_REALTIME","awarded_score":-2.0,"ledger_event_id":"led_cn"}),
            // Contradictory granted=false with GRANTED_REALTIME on compute
            serde_json::json!({"idempotency_key":"comp-contra","user_id":"ada","granted":false,"decision_code":"GRANTED_REALTIME","awarded_score":0.0,"ledger_event_id":null}),
            // RETRYABLE_POOL_SHORTFALL in 200 on compute
            serde_json::json!({"idempotency_key":"comp-shortfall","user_id":"ada","granted":false,"decision_code":"RETRYABLE_POOL_SHORTFALL","awarded_score":0.0,"ledger_event_id":null}),
            // Unknown rejection code on compute
            serde_json::json!({"idempotency_key":"comp-unknown","user_id":"ada","granted":false,"decision_code":"REJECTED_SOMETHING_ELSE","awarded_score":0.0,"ledger_event_id":null}),
            // Proof-only GRANTED_LOCKED_QUOTE on compute
            serde_json::json!({"idempotency_key":"comp-locked","user_id":"ada","granted":true,"decision_code":"GRANTED_LOCKED_QUOTE","awarded_score":1.5,"ledger_event_id":"led_cl","matched_quote_id":"qt_c"}),
            // Valid terminal compute rejection
            serde_json::json!({"idempotency_key":"comp-health","user_id":"ada","granted":false,"decision_code":"REJECTED_VERIFIER_HEALTH","awarded_score":0.0,"ledger_event_id":null}),
            // Valid compute grant
            serde_json::json!({"idempotency_key":"comp-ok","user_id":"ada","granted":true,"decision_code":"GRANTED_REALTIME","awarded_score":1.87,"ledger_event_id":"led_cok"}),
        ];

        let server = tokio::spawn(async move {
            for body in outbox_responses.into_iter().chain(compute_responses) {
                let (mut s, _) = listener.accept().await.unwrap();
                let _ = read_http_request(&mut s).await;
                let encoded = body.to_string();
                write_http_response(&mut s, "200 OK", "", encoded.as_bytes()).await;
            }
        });

        runtime.flush_claims().await.unwrap();
        assert_eq!(
            *repo.completed.lock().unwrap(),
            vec![109, 110],
            "only semantically valid outbox decisions may call complete_points_claim"
        );
        assert!(repo.deferred.lock().unwrap().is_empty());

        let client = runtime.client().unwrap();
        for (key, expect_some) in [
            ("comp-budget", false),
            ("comp-neg", false),
            ("comp-contra", false),
            ("comp-shortfall", false),
            ("comp-unknown", false),
            ("comp-locked", false),
            ("comp-health", true),
            ("comp-ok", true),
        ] {
            let payload = serde_json::json!({
                "idempotency_key": key,
                "user_id": "ada",
                "claim_type": "VERIFIER_UPTIME_30M",
            });
            let got = client.claim_compute(&payload).await;
            assert_eq!(
                got.is_some(),
                expect_some,
                "unexpected claim_compute outcome for {key}: {got:?}"
            );
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn flush_claims_records_4xx_and_defer_failure_anomalies_and_exports_prometheus_metrics() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();
        let repo = Arc::new(FakePointsRepo::with_claims(vec![
            pending_claim(201, 5, "k-409-stuck"),
            pending_claim(202, 6, "k-400-defer-fail"),
            pending_claim(203, 1, "k-bad-200"),
            pending_claim(204, 1, "k-legacy-budget-defer-fail"),
            pending_claim(205, 1, "k-shortfall-defer-fail"),
            pending_claim(206, 1, "k-malformed-200"),
            pending_claim(207, 1, "k-ok-after-anomalies"),
            pending_claim(208, 1, "k-401-auth-fail"),
        ]));
        repo.fail_defer_for(202);
        repo.fail_defer_for(204);
        repo.fail_defer_for(205);
        let runtime = PointsRuntime::new(repo.clone(), ScoringMode::Microservice, Some(client));

        let server = tokio::spawn(async move {
            // 201: repeated 409 conflict (attempts=5)
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "409 Conflict", "", br#"{"detail":"conflict"}"#).await;

            // 202: repeated 400 rejected (attempts=6) + simulated defer_points_claim DB error
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "400 Bad Request",
                "",
                br#"{"detail":"bad request"}"#,
            )
            .await;

            // 203: semantically invalid 200
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"idempotency_key":"k-bad-200","user_id":"ada","granted":true,"decision_code":"GRANTED_REALTIME","awarded_score":-5.0,"ledger_event_id":"led_x"}"#,
            )
            .await;

            // 204: legacy REJECTED_POOL_BUDGET + simulated defer_points_claim DB error (must NOT abort tick or leak DataError!)
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"idempotency_key":"k-legacy-budget-defer-fail","user_id":"ada","granted":false,"decision_code":"REJECTED_POOL_BUDGET","awarded_score":0.0,"ledger_event_id":null}"#,
            )
            .await;

            // 205: 429 unquoted shortfall + simulated defer_points_claim DB error (must NOT abort tick or leak DataError!)
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "429 Too Many Requests",
                "",
                br#"{"detail":{"code":"RETRYABLE_POOL_SHORTFALL","scope":"unquoted_only","retry_after_secs":30}}"#,
            )
            .await;

            // 206: malformed 200 JSON body
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "200 OK", "", b"not-json").await;

            // 207: healthy claim must STILL settle in the same tick!
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"idempotency_key":"k-ok-after-anomalies","user_id":"ada","granted":true,"decision_code":"GRANTED_REALTIME","awarded_score":4.0,"ledger_event_id":"led_207"}"#,
            )
            .await;

            // 208: 401 auth failure -> records auth_failed and stops tick
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "401 Unauthorized", "", br#"{"detail":"bad token"}"#).await;
        });

        runtime.flush_claims().await.expect(
            "defer_points_claim errors must be handled uniformly without propagating DataError",
        );
        assert_eq!(*repo.completed.lock().unwrap(), vec![207]);
        assert_eq!(*repo.deferred.lock().unwrap(), vec![(201, 5, 300)]);

        let mut rendered = String::new();
        runtime.outbox_metrics().append_metrics(&mut rendered);
        assert!(rendered
            .contains("proofmesh_rust_points_outbox_anomalies_total{kind=\"conflict_409\"} 1\n"));
        assert!(rendered
            .contains("proofmesh_rust_points_outbox_anomalies_total{kind=\"rejected_4xx\"} 1\n"));
        assert!(rendered
            .contains("proofmesh_rust_points_outbox_anomalies_total{kind=\"auth_failed\"} 1\n"));
        assert!(rendered
            .contains("proofmesh_rust_points_outbox_anomalies_total{kind=\"malformed_2xx\"} 1\n"));
        assert!(rendered
            .contains("proofmesh_rust_points_outbox_anomalies_total{kind=\"invalid_2xx\"} 1\n"));
        assert!(rendered.contains(
            "proofmesh_rust_points_outbox_anomalies_total{kind=\"legacy_pool_budget\"} 1\n"
        ));
        assert!(rendered
            .contains("proofmesh_rust_points_outbox_anomalies_total{kind=\"defer_error\"} 3\n"));
        assert!(
            !rendered.contains("kind=\"repeated_4xx\""),
            "repeated_4xx must NOT live inside proofmesh_rust_points_outbox_anomalies_total (would double-count): {rendered}"
        );
        assert!(
            rendered.contains("# HELP proofmesh_rust_points_outbox_repeated_4xx_total ")
                && rendered
                    .contains("# TYPE proofmesh_rust_points_outbox_repeated_4xx_total counter\n")
                && rendered.contains("proofmesh_rust_points_outbox_repeated_4xx_total 2\n"),
            "repeated_4xx must be exported as its own counter family: {rendered}"
        );
        server.await.unwrap();
    }

    #[test]
    fn validate_claim_decision_enforces_user_id_trimming_and_reversal_fields() {
        // Non-REVERSAL must require non-empty trimmed user_id on BOTH request and response.
        for claim_type in ["PROOF_SOLVED", "DECOMP_ACCEPTED", "VERIFIER_UPTIME_30M"] {
            assert_eq!(
                validate_claim_decision(
                    &serde_json::json!({
                        "idempotency_key": "k-no-user",
                        "claim_type": claim_type,
                    }),
                    &serde_json::json!({
                        "idempotency_key": "k-no-user",
                        "user_id": "ada",
                        "granted": true,
                        "decision_code": "GRANTED_REALTIME",
                        "awarded_score": 2.0,
                        "ledger_event_id": "led_1",
                    })
                ),
                ClaimDecisionVerdict::Invalid,
                "{claim_type} without request user_id must be rejected"
            );
            assert_eq!(
                validate_claim_decision(
                    &serde_json::json!({
                        "idempotency_key": "k-no-resp-user",
                        "user_id": "ada",
                        "claim_type": claim_type,
                    }),
                    &serde_json::json!({
                        "idempotency_key": "k-no-resp-user",
                        "granted": true,
                        "decision_code": "GRANTED_REALTIME",
                        "awarded_score": 2.0,
                        "ledger_event_id": "led_1",
                    })
                ),
                ClaimDecisionVerdict::Invalid,
                "{claim_type} without response user_id must be rejected"
            );
        }

        // Whitespace-padded request/response user_id and idempotency_key match after trim
        // (matching Pydantic strip_whitespace=True).
        assert_eq!(
            validate_claim_decision(
                &serde_json::json!({
                    "idempotency_key": "  k-trim  ",
                    "user_id": "  ada  ",
                    "claim_type": "PROOF_SOLVED",
                }),
                &serde_json::json!({
                    "idempotency_key": "k-trim",
                    "user_id": "ada",
                    "granted": true,
                    "decision_code": "GRANTED_REALTIME",
                    "awarded_score": 3.25,
                    "ledger_event_id": "led_trim",
                })
            ),
            ClaimDecisionVerdict::ValidTerminal
        );
        assert_eq!(
            validate_claim_decision(
                &serde_json::json!({
                    "idempotency_key": "k-blank-user",
                    "user_id": "   ",
                    "claim_type": "PROOF_SOLVED",
                }),
                &serde_json::json!({
                    "idempotency_key": "k-blank-user",
                    "user_id": "   ",
                    "granted": true,
                    "decision_code": "GRANTED_REALTIME",
                    "awarded_score": 3.25,
                    "ledger_event_id": "led_blank",
                })
            ),
            ClaimDecisionVerdict::Invalid
        );

        // REVERSAL must require non-empty trimmed response user_id and valid optional matched_quote_id.
        let reversal_req = serde_json::json!({
            "idempotency_key": "k-rev-strict",
            "claim_type": "REVERSAL",
        });
        for bad_reversal in [
            serde_json::json!({
                "idempotency_key": "k-rev-strict",
                "granted": true,
                "decision_code": "REVERSED",
                "awarded_score": -5.0,
                "ledger_event_id": "led_rev",
            }),
            serde_json::json!({
                "idempotency_key": "k-rev-strict",
                "user_id": "   ",
                "granted": true,
                "decision_code": "REVERSED",
                "awarded_score": -5.0,
                "ledger_event_id": "led_rev",
            }),
            serde_json::json!({
                "idempotency_key": "k-rev-strict",
                "user_id": "ada",
                "granted": true,
                "decision_code": "REVERSED",
                "awarded_score": -5.0,
                "ledger_event_id": "led_rev",
                "matched_quote_id": "   ",
            }),
            serde_json::json!({
                "idempotency_key": "k-rev-strict",
                "user_id": "ada",
                "granted": true,
                "decision_code": "REVERSED",
                "awarded_score": -5.0,
                "ledger_event_id": "led_rev",
                "matched_quote_id": 123,
            }),
        ] {
            assert_eq!(
                validate_claim_decision(&reversal_req, &bad_reversal),
                ClaimDecisionVerdict::Invalid,
                "bad reversal must fail: {bad_reversal}"
            );
        }
        for good_quote in [serde_json::json!(null), serde_json::json!("qt_reversed_1")] {
            assert_eq!(
                validate_claim_decision(
                    &reversal_req,
                    &serde_json::json!({
                        "idempotency_key": "k-rev-strict",
                        "user_id": "ada",
                        "granted": true,
                        "decision_code": "REVERSED",
                        "awarded_score": -5.0,
                        "ledger_event_id": "led_rev",
                        "matched_quote_id": good_quote,
                    })
                ),
                ClaimDecisionVerdict::ValidTerminal
            );
        }
    }

    #[tokio::test]
    async fn non_503_server_errors_trip_breakers_and_401_403_half_open_never_clears_breaker() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();

        let server = tokio::spawn(async move {
            // 1. HTTP 500 with RETRYABLE_CLOCK_SKEW must trip outbox_breaker (only 503 is allowed!).
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "500 Internal Server Error",
                "",
                br#"{"detail":{"code":"RETRYABLE_CLOCK_SKEW","retryable":true}}"#,
            )
            .await;

            // 2. HTTP 502 with QUOTE_EXPIRED_DURING_PROMOTION must trip read_breaker (only 503 is allowed!).
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "502 Bad Gateway",
                "",
                br#"{"detail":{"code":"QUOTE_EXPIRED_DURING_PROMOTION","retryable":true}}"#,
            )
            .await;

            // 3. HTTP 504 with QUOTE_EXPIRED_DURING_RENEWAL must trip read_breaker.
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "504 Gateway Timeout",
                "",
                br#"{"detail":{"code":"QUOTE_EXPIRED_DURING_RENEWAL","retryable":true}}"#,
            )
            .await;

            // 4. Half-open read_breaker probe receiving 401 must NOT clear read_breaker!
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "401 Unauthorized", "", br#"{"detail":"bad token"}"#).await;

            // 5. Half-open outbox_breaker probe receiving 403 must keep outbox_breaker closed!
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "403 Forbidden", "", br#"{"detail":"forbidden"}"#).await;
        });

        assert_eq!(
            client
                .try_claim(&serde_json::json!({"idempotency_key": "k-500"}))
                .await,
            Err(ClaimDeliveryError::TransportDown)
        );
        assert!(
            !client.outbox_available(),
            "HTTP 500 must trip outbox_breaker even with RETRYABLE_CLOCK_SKEW"
        );

        let quote_payload = serde_json::json!({"user_id": "ada", "targets": []});
        assert_eq!(
            client.try_quotes(&quote_payload).await,
            Err(QuoteRequestError::Failed)
        );
        assert!(
            !client.available(),
            "HTTP 502 must trip read_breaker even with QUOTE_EXPIRED_DURING_PROMOTION"
        );
        client.expire_breakers_for_test();

        assert_eq!(
            client.try_quotes(&quote_payload).await,
            Err(QuoteRequestError::Failed)
        );
        assert!(
            !client.available(),
            "HTTP 504 must trip read_breaker even with QUOTE_EXPIRED_DURING_RENEWAL"
        );
        client.expire_breakers_for_test();

        // Half-open probe gets 401 -> send_raw must NOT clear read_breaker!
        assert_eq!(
            client.try_quotes(&quote_payload).await,
            Err(QuoteRequestError::Failed)
        );
        assert!(
            !client.available(),
            "401 on half-open probe must NOT clear breaker via record_transport_healthy"
        );

        // Half-open outbox probe gets 403 -> AuthFailed(403) and breaker stays closed.
        assert_eq!(
            client
                .try_claim(&serde_json::json!({"idempotency_key": "k-403"}))
                .await,
            Err(ClaimDeliveryError::AuthFailed { status: 403 })
        );
        assert!(!client.outbox_available());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn points_client_caches_leaderboard_and_quota_and_isolates_claim_shortfall_503() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();
        let server = tokio::spawn(async move {
            for expected_prefix in [
                "GET /v1/leaderboard ",
                "GET /v1/members/alice/quota-snapshot ",
                "POST /v1/claims ",
                "GET /v1/members/bob/quota-snapshot ",
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (headers, _) = read_http_request(&mut stream).await;
                assert!(
                    headers.starts_with(expected_prefix),
                    "expected {expected_prefix}, got {headers}"
                );
                let (status, body) = match expected_prefix {
                    "GET /v1/leaderboard " => (
                        "200 OK",
                        r#"{"scoring_source":"proofmesh-points","members":[]}"#,
                    ),
                    "GET /v1/members/alice/quota-snapshot " => {
                        ("200 OK", r#"{"user_id":"alice","extra_leases":2}"#)
                    }
                    "POST /v1/claims " => (
                        "503 Service Unavailable",
                        r#"{"detail":"solve_pool shortfall"}"#,
                    ),
                    _ => ("200 OK", r#"{"user_id":"bob","extra_leases":1}"#),
                };
                write_http_response(&mut stream, status, "", body.as_bytes()).await;
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(80), listener.accept())
                    .await
                    .is_err()
            );
        });

        let lb1 = client.leaderboard().await.expect("first leaderboard");
        let lb2 = client.leaderboard().await.expect("cached leaderboard");
        assert_eq!(lb1, lb2);

        let q1 = client.quota("alice").await.expect("first quota");
        let q2 = client.quota("alice").await.expect("cached quota");
        assert_eq!(q1, q2);

        // Outbox 503 trips ONLY outbox_breaker, never read_breaker.
        let claim_res = client
            .try_claim(&serde_json::json!({"idempotency_key": "k1"}))
            .await;
        assert_eq!(claim_res, Err(ClaimDeliveryError::TransportDown));
        assert!(!client.outbox_available());
        assert!(client.available());

        // Subsequent read RPC for another user still succeeds immediately.
        let bob = client
            .quota("bob")
            .await
            .expect("bob quota after outbox 503");
        assert_eq!(bob["extra_leases"], 1);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn flush_claims_parks_422_unprocessable_without_tripping_breaker_and_records_metrics() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            PointsServiceClient::new(&format!("http://{addr}"), "test-token".into()).unwrap();
        let repo = Arc::new(FakePointsRepo::with_claims(vec![
            pending_claim(301, 1, "k-422-invalid"),
            pending_claim(302, 1, "k-ok-after-422"),
        ]));
        let runtime = PointsRuntime::new(repo.clone(), ScoringMode::Microservice, Some(client));

        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "422 Unprocessable Entity",
                "",
                br#"{"detail":"idempotency_key exceeds 1800 UTF-8 bytes"}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "200 OK",
                "",
                br#"{"idempotency_key":"k-ok-after-422","user_id":"ada","granted":true,"decision_code":"GRANTED_REALTIME","awarded_score":2.0,"ledger_event_id":"led_302"}"#,
            )
            .await;
        });

        let processed = runtime.flush_claims().await.unwrap();
        assert_eq!(processed, 2);
        assert_eq!(*repo.parked.lock().unwrap(), vec![(301, 1)]);
        assert!(repo.deferred.lock().unwrap().is_empty());
        assert_eq!(*repo.completed.lock().unwrap(), vec![302]);
        assert!(runtime.client().unwrap().outbox_available());

        let mut rendered = String::new();
        runtime.outbox_metrics().append_metrics(&mut rendered);
        assert!(rendered
            .contains("proofmesh_rust_points_outbox_anomalies_total{kind=\"rejected_4xx\"} 1\n"));
        assert!(rendered.contains("proofmesh_rust_points_outbox_repeated_4xx_total 0\n"));
        server.await.unwrap();
    }

    #[test]
    fn validate_claim_decision_supports_origin_dev_split_invalidated_and_subtree_rejection_codes() {
        let split_req = serde_json::json!({
            "claim_type": "SPLIT_INVALIDATED",
            "idempotency_key": "pm-host:v3:SPLIT_INVALIDATED:1:t:4:root:1:REPLAN",
            "user_id": "ada",
            "member_login": "ada",
            "task_id": "t",
            "node_id": "root",
            "node_version": 1,
            "reason": "REPLAN",
            "root_budget_difficulty": "normal",
        });

        // 1. SPLIT_INVALIDATED with reversed dividend(s): granted=true, REVERSED, awarded_score < 0, ledger_event_id present
        assert_eq!(
            validate_claim_decision(
                &split_req,
                &serde_json::json!({
                    "idempotency_key": "pm-host:v3:SPLIT_INVALIDATED:1:t:4:root:1:REPLAN",
                    "user_id": "ada",
                    "granted": true,
                    "decision_code": "REVERSED",
                    "awarded_score": -1.25,
                    "matched_quote_id": null,
                    "ledger_event_id": "led_rev_split_1",
                    "reversal_ledger_ids": ["led_rev_split_1"],
                    "low_quality_split_penalty": 0,
                })
            ),
            ClaimDecisionVerdict::ValidTerminal
        );

        // 2. SPLIT_INVALIDATED with no prior dividend to reverse (or REPLAN->TAUTOLOGICAL_SPLIT upgrade): granted=true, SPLIT_INVALIDATED, awarded_score=0.0, ledger_event_id=null
        assert_eq!(
            validate_claim_decision(
                &split_req,
                &serde_json::json!({
                    "idempotency_key": "pm-host:v3:SPLIT_INVALIDATED:1:t:4:root:1:REPLAN",
                    "user_id": "ada",
                    "granted": true,
                    "decision_code": "SPLIT_INVALIDATED",
                    "awarded_score": 0.0,
                    "matched_quote_id": null,
                    "ledger_event_id": null,
                    "reversal_ledger_ids": [],
                    "low_quality_split_penalty": 1,
                })
            ),
            ClaimDecisionVerdict::ValidTerminal
        );

        // 3. SPLIT_INVALIDATED idempotent no-op: granted=false, SPLIT_ALREADY_INVALIDATED, awarded_score=0.0, ledger_event_id=null
        assert_eq!(
            validate_claim_decision(
                &split_req,
                &serde_json::json!({
                    "idempotency_key": "pm-host:v3:SPLIT_INVALIDATED:1:t:4:root:1:REPLAN",
                    "user_id": "ada",
                    "granted": false,
                    "decision_code": "SPLIT_ALREADY_INVALIDATED",
                    "awarded_score": 0.0,
                    "matched_quote_id": null,
                    "ledger_event_id": null,
                    "reversal_ledger_ids": [],
                    "low_quality_split_penalty": 1,
                })
            ),
            ClaimDecisionVerdict::ValidTerminal
        );

        // Invalid SPLIT_INVALIDATED shapes MUST fail closed!
        for bad in [
            serde_json::json!({"idempotency_key":"pm-host:v3:SPLIT_INVALIDATED:1:t:4:root:1:REPLAN","user_id":"ada","granted":true,"decision_code":"REVERSED","awarded_score":1.0,"matched_quote_id":null,"ledger_event_id":"led_1"}),
            serde_json::json!({"idempotency_key":"pm-host:v3:SPLIT_INVALIDATED:1:t:4:root:1:REPLAN","user_id":"ada","granted":true,"decision_code":"REVERSED","awarded_score":0.0,"matched_quote_id":null,"ledger_event_id":"led_1"}),
            serde_json::json!({"idempotency_key":"pm-host:v3:SPLIT_INVALIDATED:1:t:4:root:1:REPLAN","user_id":"ada","granted":true,"decision_code":"REVERSED","awarded_score":-1.0,"matched_quote_id":null,"ledger_event_id":null}),
            serde_json::json!({"idempotency_key":"pm-host:v3:SPLIT_INVALIDATED:1:t:4:root:1:REPLAN","user_id":"ada","granted":false,"decision_code":"SPLIT_INVALIDATED","awarded_score":0.0,"matched_quote_id":null,"ledger_event_id":null}),
            serde_json::json!({"idempotency_key":"pm-host:v3:SPLIT_INVALIDATED:1:t:4:root:1:REPLAN","user_id":"ada","granted":true,"decision_code":"SPLIT_ALREADY_INVALIDATED","awarded_score":0.0,"matched_quote_id":null,"ledger_event_id":null}),
            serde_json::json!({"idempotency_key":"pm-host:v3:SPLIT_INVALIDATED:1:t:4:root:1:REPLAN","user_id":"ada","granted":true,"decision_code":"SPLIT_INVALIDATED","awarded_score":-0.5,"matched_quote_id":null,"ledger_event_id":null}),
            serde_json::json!({"idempotency_key":"pm-host:v3:SPLIT_INVALIDATED:1:t:4:root:1:REPLAN","user_id":"ada","granted":true,"decision_code":"SPLIT_INVALIDATED","awarded_score":0.0,"matched_quote_id":null,"ledger_event_id":"led_bad"}),
            serde_json::json!({"idempotency_key":"pm-host:v3:SPLIT_INVALIDATED:1:t:4:root:1:REPLAN","user_id":"ada","granted":true,"decision_code":"SPLIT_INVALIDATED","awarded_score":0.0,"matched_quote_id":"qt_bad","ledger_event_id":null}),
            serde_json::json!({"idempotency_key":"pm-host:v3:SPLIT_INVALIDATED:1:t:4:root:1:REPLAN","user_id":"bob","granted":true,"decision_code":"SPLIT_INVALIDATED","awarded_score":0.0,"matched_quote_id":null,"ledger_event_id":null}),
            serde_json::json!({"idempotency_key":"pm-host:v3:SPLIT_INVALIDATED:1:t:4:root:1:REPLAN","user_id":"ada","granted":false,"decision_code":"REJECTED_UNKNOWN","awarded_score":0.0,"matched_quote_id":null,"ledger_event_id":null}),
        ] {
            assert_eq!(
                validate_claim_decision(&split_req, &bad),
                ClaimDecisionVerdict::Invalid,
                "malformed SPLIT_INVALIDATED response must be rejected: {bad}"
            );
        }

        // New origin/dev subtree rejection codes on PROOF_SOLVED
        let proof_req = serde_json::json!({
            "idempotency_key": "k-proof-sub",
            "user_id": "ada",
            "claim_type": "PROOF_SOLVED",
        });
        for code in [
            "REJECTED_SUBTREE_MISMATCH",
            "REJECTED_UNMIGRATED_SUBTREE",
            "REJECTED_SUBTREE_CAP",
        ] {
            assert_eq!(
                validate_claim_decision(
                    &proof_req,
                    &serde_json::json!({
                        "idempotency_key": "k-proof-sub",
                        "user_id": "ada",
                        "granted": false,
                        "decision_code": code,
                        "awarded_score": 0.0,
                        "matched_quote_id": null,
                        "ledger_event_id": null,
                    })
                ),
                ClaimDecisionVerdict::ValidTerminal,
                "PROOF_SOLVED must accept {code}"
            );
        }
        // DECOMP-only subtree codes must NOT be accepted on PROOF_SOLVED
        for code in ["REJECTED_INVALIDATED_SPLIT", "PENDING_SUBTREE_MERGE"] {
            assert_eq!(
                validate_claim_decision(
                    &proof_req,
                    &serde_json::json!({
                        "idempotency_key": "k-proof-sub",
                        "user_id": "ada",
                        "granted": false,
                        "decision_code": code,
                        "awarded_score": 0.0,
                        "matched_quote_id": null,
                        "ledger_event_id": null,
                    })
                ),
                ClaimDecisionVerdict::Invalid,
                "PROOF_SOLVED must reject decomp-only {code}"
            );
        }

        // New origin/dev subtree rejection codes on DECOMP_ACCEPTED
        let decomp_req = serde_json::json!({
            "idempotency_key": "k-decomp-sub",
            "user_id": "ada",
            "claim_type": "DECOMP_ACCEPTED",
        });
        for code in [
            "REJECTED_SUBTREE_MISMATCH",
            "REJECTED_UNMIGRATED_SUBTREE",
            "REJECTED_SUBTREE_CAP",
            "REJECTED_INVALIDATED_SPLIT",
            "PENDING_SUBTREE_MERGE",
        ] {
            assert_eq!(
                validate_claim_decision(
                    &decomp_req,
                    &serde_json::json!({
                        "idempotency_key": "k-decomp-sub",
                        "user_id": "ada",
                        "granted": false,
                        "decision_code": code,
                        "awarded_score": 0.0,
                        "matched_quote_id": null,
                        "ledger_event_id": null,
                    })
                ),
                ClaimDecisionVerdict::ValidTerminal,
                "DECOMP_ACCEPTED must accept {code}"
            );
        }
    }
}
