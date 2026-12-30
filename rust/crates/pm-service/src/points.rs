use pm_data::{DataError, PointsRepository};
use pm_domain::DomainError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SCORING_MODE_KEY: &str = "scoring_mode";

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

#[derive(Debug, Serialize)]
pub struct ScoringSetting {
    pub value: ScoringMode,
    pub startup: ScoringMode,
    pub overridden: bool,
    pub version: i64,
}

pub struct PointsRuntime {
    repo: Arc<dyn PointsRepository>,
    startup: ScoringMode,
    client: Option<PointsServiceClient>,
    pmev_token: Option<String>,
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
        }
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
        Ok(ScoringSetting {
            value: effective,
            startup: self.startup,
            overridden: value.is_some(),
            version,
        })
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
        Ok(ScoringSetting {
            value: value.unwrap_or(self.startup),
            startup: self.startup,
            overridden: value.is_some(),
            version: record.version,
        })
    }

    pub async fn mode(&self) -> ScoringMode {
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

    pub async fn flush_claims(&self) -> Result<(), DataError> {
        let Some(client) = self.client().filter(|client| client.available()) else {
            return Ok(());
        };
        for _ in 0..16 {
            let Some(event) = self.repo.next_points_claim().await? else {
                break;
            };
            let Some(result) = client.claim(&event.payload).await else {
                break;
            };
            if result.get("idempotency_key") == event.payload.get("idempotency_key")
                && result.get("granted").is_some_and(Value::is_boolean)
            {
                self.repo
                    .complete_points_claim(event.event_id, &result)
                    .await?;
            }
        }
        Ok(())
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

pub struct PointsServiceClient {
    http: reqwest::Client,
    base_url: reqwest::Url,
    token: String,
    retry_after: Mutex<Option<Instant>>,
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
            retry_after: Mutex::new(None),
        })
    }

    fn available(&self) -> bool {
        self.retry_after
            .lock()
            .is_ok_and(|next| next.is_none_or(|next| Instant::now() >= next))
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Option<Value> {
        {
            let mut breaker = self.retry_after.lock().ok()?;
            if let Some(next) = *breaker {
                if Instant::now() < next {
                    return None;
                }
                *breaker = Some(Instant::now() + Duration::from_secs(2));
            }
        }
        let result = async {
            request
                .bearer_auth(&self.token)
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await
        }
        .await;
        match result {
            Ok(value) => {
                *self.retry_after.lock().ok()? = None;
                Some(value)
            }
            Err(error) => {
                if error.is_timeout()
                    || error.is_connect()
                    || error.status().is_some_and(|s| s.is_server_error())
                {
                    *self.retry_after.lock().ok()? = Some(Instant::now() + Duration::from_secs(2));
                }
                None
            }
        }
    }

    pub async fn quotes(&self, payload: &Value) -> Option<Value> {
        self.send(
            self.http
                .post(self.base_url.join("v1/quotes").ok()?)
                .json(payload),
        )
        .await
    }

    pub async fn claim(&self, payload: &Value) -> Option<Value> {
        self.send(
            self.http
                .post(self.base_url.join("v1/claims").ok()?)
                .json(payload),
        )
        .await
    }

    pub async fn leaderboard(&self) -> Option<Value> {
        self.send(self.http.get(self.base_url.join("v1/leaderboard").ok()?))
            .await
    }

    pub async fn incentive_policy(&self) -> Option<Value> {
        let policy = self
            .send(
                self.http
                    .get(self.base_url.join("v1/incentive-policy-public").ok()?),
            )
            .await?;
        let highlights = policy["highlights"]
            .as_array()?
            .iter()
            .filter_map(|entry| {
                Some(serde_json::json!({
                    "badge": entry["badge"].as_str()?,
                    "title": entry["title"].as_str()?,
                    "summary": entry["summary"].as_str()?,
                }))
            })
            .collect::<Vec<_>>();
        Some(serde_json::json!({
            "headline": policy["headline"].as_str()?,
            "lock_window_hours": policy["lock_window_hours"].as_u64()?,
            "highlights": highlights,
        }))
    }

    pub async fn quota(&self, member: &str) -> Option<Value> {
        let mut url = self.base_url.join("v1/members/").ok()?;
        url.path_segments_mut()
            .ok()?
            .pop_if_empty()
            .extend([member, "quota-snapshot"]);
        self.send(self.http.get(url)).await
    }
}

/// Enrich scored rows with host-side participation and activity metadata.
pub fn combine_leaderboards(mut points: Value, native: &Value) -> Value {
    for key in ["tasks_total", "tasks_merged", "models", "harnesses"] {
        if let Some(value) = native.get(key) {
            points[key] = value.clone();
        }
    }
    if let (Some(members), Some(native_members)) = (
        points["members"].as_array_mut(),
        native["members"].as_array(),
    ) {
        for member in members {
            let matching = native_members.iter().find(|row| {
                member["member"]
                    .as_str()
                    .is_some_and(|name| row["member"] == name)
            });
            if let (Some(scored), Some(metadata)) =
                (member.as_object_mut(), matching.and_then(Value::as_object))
            {
                for (key, value) in metadata {
                    if !key.contains("score") && key != "share_pct" {
                        scored.entry(key.clone()).or_insert_with(|| value.clone());
                    }
                }
            }
        }
    }
    points
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
}
