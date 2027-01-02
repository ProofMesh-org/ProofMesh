use crate::auth::AuthContext;
use crate::points::{PointsRuntime, QuoteRequestError};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

pub(crate) const REWARD_GUIDANCE: &str = "🔥 [REWARD HIGHLIGHT] Prioritize HIGH_BOUNTY bottlenecks (STALLED_HARD_BONE_BOUNTY), advance the critical path with useful decompositions (CRITICAL_PATH_BONUS), and keep PMEV verifiers healthy (HEALTHY_VERIFIER_UPTIME_BONUS). Base quotes lock for 3 hours. Healthy PMEV verifiers can earn standby and verification rewards each 30-minute window. Higher earned scores can unlock more concurrent leases.";

const MAX_QUOTE_TARGETS: usize = 100;
const CONFIRMED_LEASE_TARGET_DB_TIMEOUT: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, Copy)]
pub struct ConfirmedLeaseTarget<'a> {
    pub task_id: &'a str,
    pub node_id: &'a str,
    pub lease_epoch: i32,
    pub member_id: &'a str,
    pub as_of: f64,
}

fn key(node: &Value, task_id: Option<&str>, catalogue: bool) -> Option<(String, String)> {
    let task_id = node.get("task_id").and_then(Value::as_str).or(task_id)?;
    // An empty node id asks the repository for the catalogue task's root.
    let node_id = if catalogue {
        ""
    } else {
        node.get("node_id")?.as_str()?
    };
    Some((task_id.to_owned(), node_id.to_owned()))
}

fn visit_nodes(payload: &mut Value, mut visit: impl FnMut(&mut Value, Option<&str>)) {
    if let Some(tasks) = payload.as_array_mut() {
        for task in tasks {
            visit(task, None);
        }
        return;
    }
    let task_id = payload
        .get("task_id")
        .or_else(|| payload.pointer("/task/task_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    visit(payload, task_id.as_deref());
    for field in ["nodes", "items", "queue"] {
        if let Some(nodes) = payload.get_mut(field).and_then(Value::as_array_mut) {
            for node in nodes {
                visit(node, task_id.as_deref());
            }
        }
    }
    for field in ["node", "root"] {
        if let Some(node) = payload.get_mut(field) {
            visit(node, task_id.as_deref());
        }
    }
}

fn public_quote(row: &Value) -> Option<Value> {
    let score = row.get("quoted_score")?.as_f64()?;
    let tier = row.get("reward_tier")?.as_str()?;
    if !matches!(tier, "HIGH_BOUNTY" | "BOOSTED" | "STANDARD") || score < 0.0 {
        return None;
    }
    let expires_at =
        pm_domain::runtime_meta::sanitize_deployed_at(row.get("expires_at")?.as_str()?)?;
    let locked_at = pm_domain::runtime_meta::sanitize_deployed_at(row.get("locked_at")?.as_str()?)?;
    let highlight = if tier == "HIGH_BOUNTY" {
        format!("🔥 [HIGH_BOUNTY REWARD: +{score:.1} pts | 3h Price-Locked]")
    } else {
        format!("[{tier}: +{score:.1} pts | 3h Price-Locked]")
    };
    let mut public = json!({
        "target_key": row.get("target_key")?.as_str()?,
        "quoted_score": score,
        "reward_tier": tier,
        "reward_badge": row.get("reward_badge")?.as_str()?,
        "quote_id": row.get("quote_id")?.as_str()?,
        "locked_at": locked_at,
        "expires_at": expires_at,
        "cache_hit": row.get("cache_hit")?.as_bool()?,
        "reward_highlight": highlight,
    });
    if let Some(
        hint @ ("base_quote_subject_to_subtree_cap"
        | "estimated_after_merge_subject_to_subtree_cap"),
    ) = row.get("score_hint").and_then(Value::as_str)
    {
        public["score_hint"] = json!(hint);
        public["reward_highlight"] =
            json!(format!("{highlight} (base quote, subject to subtree cap)"));
    }
    Some(public)
}

/// Lock and return a sanitized member-specific quote for one confirmed active
/// lease owned by `target.member_id` at `target.lease_epoch`.
pub(crate) fn extract_confirmed_lease_coords(
    lease: &Value,
    expected_status: &str,
    epoch_field: &str,
) -> Option<(String, String, i32)> {
    if lease.get("status").and_then(Value::as_str) != Some(expected_status) {
        return None;
    }
    let task_id = lease.get("task_id").and_then(Value::as_str)?;
    let node_id = lease.get("node_id").and_then(Value::as_str)?;
    let lease_epoch = lease
        .get(epoch_field)
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())?;
    Some((task_id.to_owned(), node_id.to_owned(), lease_epoch))
}

pub(crate) fn is_replayed_decomposition_result(result: &Value) -> bool {
    result
        .pointer("/replayed")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || result
            .pointer("/decomposition/replayed")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

pub(crate) fn kept_claim_pointer(payload: &Value, prefix: &str) -> Option<&'static str> {
    let (nested, flat) = match prefix {
        "/result" => ("/result/decomposition/kept_claim", "/result/kept_claim"),
        "" => ("/decomposition/kept_claim", "/kept_claim"),
        _ => return None,
    };
    if payload.pointer(nested).is_some_and(Value::is_object) {
        Some(nested)
    } else if payload.pointer(flat).is_some_and(Value::is_object) {
        Some(flat)
    } else {
        None
    }
}

pub(crate) fn apply_confirmed_lease_quote(
    payload: &mut Value,
    lease_pointer: &str,
    quote: Value,
    as_of: f64,
) -> bool {
    let Some(target_mut) = payload.pointer_mut(lease_pointer) else {
        return false;
    };
    target_mut["reward_quote"] = quote;
    payload["reward_highlights"] = json!([REWARD_GUIDANCE]);
    payload["reward_quote_as_of"] = json!(as_of);
    true
}

pub(crate) async fn attach_confirmed_lease_reward(
    runtime: Option<&PointsRuntime>,
    member_id: Option<&str>,
    payload: &mut Value,
    lease_pointer: &str,
    expected_status: &str,
    epoch_field: &str,
    as_of: f64,
) {
    if let (Some(runtime), Some(member_id), Some((task_id, node_id, lease_epoch))) = (
        runtime,
        member_id,
        payload
            .pointer(lease_pointer)
            .and_then(|lease| extract_confirmed_lease_coords(lease, expected_status, epoch_field)),
    ) {
        if let Some(quote) = confirm_lease_quote_inner(
            runtime,
            ConfirmedLeaseTarget {
                task_id: &task_id,
                node_id: &node_id,
                lease_epoch,
                member_id,
                as_of,
            },
            false,
        )
        .await
        {
            if let Some(target_mut) = payload.pointer_mut(lease_pointer) {
                target_mut["reward_quote"] = quote;
            }
        }
    }
    payload["reward_highlights"] = json!([REWARD_GUIDANCE]);
    payload["reward_quote_as_of"] = json!(as_of);
}

/// Readback variant for `get_verification_job`: downgrades missing/completed
/// targets to `debug!` and ONLY injects `reward_highlights` /
/// `reward_quote_as_of` when a personal `reward_quote` was actually attached.
pub(crate) async fn attach_confirmed_lease_reward_if_quoted(
    runtime: Option<&PointsRuntime>,
    member_id: Option<&str>,
    payload: &mut Value,
    lease_pointer: &str,
    expected_status: &str,
    epoch_field: &str,
    as_of: f64,
) -> bool {
    let (Some(runtime), Some(member_id), Some((task_id, node_id, lease_epoch))) = (
        runtime,
        member_id,
        payload
            .pointer(lease_pointer)
            .and_then(|lease| extract_confirmed_lease_coords(lease, expected_status, epoch_field)),
    ) else {
        return false;
    };
    let Some(quote) = confirm_lease_quote_inner(
        runtime,
        ConfirmedLeaseTarget {
            task_id: &task_id,
            node_id: &node_id,
            lease_epoch,
            member_id,
            as_of,
        },
        true,
    )
    .await
    else {
        return false;
    };
    apply_confirmed_lease_quote(payload, lease_pointer, quote, as_of)
}

pub async fn confirm_lease_quote(
    runtime: &PointsRuntime,
    target: ConfirmedLeaseTarget<'_>,
) -> Option<Value> {
    confirm_lease_quote_inner(runtime, target, false).await
}

async fn confirm_lease_quote_inner(
    runtime: &PointsRuntime,
    target: ConfirmedLeaseTarget<'_>,
    missing_is_debug: bool,
) -> Option<Value> {
    let client = runtime.active_client().await?;
    let log_skip = |reason: &str| {
        tracing::warn!(
            task_id = target.task_id,
            node_id = target.node_id,
            lease_epoch = target.lease_epoch,
            member_id = target.member_id,
            "{reason}"
        );
    };
    for attempt in 0..2 {
        let confirmed = match tokio::time::timeout(
            CONFIRMED_LEASE_TARGET_DB_TIMEOUT,
            runtime.repository().point_confirmed_lease_quote_target(
                target.task_id,
                target.node_id,
                target.lease_epoch,
                target.member_id,
                target.as_of,
            ),
        )
        .await
        {
            Ok(Ok(Some(confirmed))) => confirmed,
            Ok(Ok(None)) => {
                if missing_is_debug {
                    tracing::debug!(
                        task_id = target.task_id,
                        node_id = target.node_id,
                        lease_epoch = target.lease_epoch,
                        member_id = target.member_id,
                        "confirmed lease quote target unavailable on readback (completed, released, or outside freshness window)"
                    );
                } else {
                    log_skip("confirmed lease quote target unavailable or lease ownership changed");
                }
                return None;
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    task_id = target.task_id,
                    node_id = target.node_id,
                    lease_epoch = target.lease_epoch,
                    member_id = target.member_id,
                    error = %pm_domain::redact_checkpoint_text(&error.to_string()),
                    "confirmed lease quote target DB query failed"
                );
                return None;
            }
            Err(_) => {
                tracing::warn!(
                    task_id = target.task_id,
                    node_id = target.node_id,
                    lease_epoch = target.lease_epoch,
                    member_id = target.member_id,
                    timeout_ms = CONFIRMED_LEASE_TARGET_DB_TIMEOUT.as_millis() as u64,
                    "confirmed lease quote target DB query timed out"
                );
                return None;
            }
        };
        let authoritative_member_id = confirmed.member_id.trim();
        if authoritative_member_id.is_empty() {
            log_skip("confirmed lease quote target missing authoritative member_id");
            return None;
        }
        let feature = confirmed.target;
        let Some(expected_target_key) = feature.get("target_key").and_then(Value::as_str) else {
            log_skip("confirmed lease quote target missing target_key");
            return None;
        };
        let quote_request = json!({
            "user_id": authoritative_member_id,
            "member_login": authoritative_member_id,
            "targets": [&feature],
        });
        let response = match client.try_quotes(&quote_request).await {
            Ok(response) => response,
            Err(QuoteRequestError::RetryableRace { status }) if attempt == 0 => {
                tracing::debug!(
                    task_id = target.task_id,
                    node_id = target.node_id,
                    lease_epoch = target.lease_epoch,
                    member_id = authoritative_member_id,
                    status,
                    "confirmed lease quote hit retryable upstream expiry race; re-verifying lease in PG before retry"
                );
                continue;
            }
            Err(_) => {
                log_skip("confirmed lease quote HTTP request failed");
                return None;
            }
        };
        if response
            .get("user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            != Some(authoritative_member_id)
        {
            log_skip("confirmed lease quote response user_id mismatch");
            return None;
        }
        let Some(rows) = response.get("quotes").and_then(Value::as_array) else {
            log_skip("confirmed lease quote response missing quotes array");
            return None;
        };
        let quote = rows.iter().find_map(|row| {
            (row.get("target_key").and_then(Value::as_str) == Some(expected_target_key))
                .then(|| public_quote(row))
                .flatten()
        });
        if quote.is_none() {
            tracing::warn!(
                task_id = target.task_id,
                node_id = target.node_id,
                lease_epoch = target.lease_epoch,
                member_id = target.member_id,
                target_key = expected_target_key,
                "confirmed lease quote missing or invalid for target_key"
            );
        }
        return quote;
    }
    None
}

/// Attach a bounded batch of browse-only member-specific quotes to already-authorized rows.
/// Callers check the live scoring mode before invoking this function.
pub async fn attach_point_quotes(
    runtime: &PointsRuntime,
    auth: &AuthContext,
    payload: &mut Value,
    now: f64,
) -> bool {
    let (Some(member_id), Some(client)) = (auth.member_id.as_deref(), runtime.client()) else {
        return false;
    };
    let catalogue = payload.is_array();
    let mut keys = Vec::new();
    let mut seen = BTreeSet::new();
    visit_nodes(payload, |node, task_id| {
        let status = node.get("status").and_then(Value::as_str);
        let eligible = if catalogue {
            status == Some("ACTIVE")
                && node.get("dispatch_enabled").and_then(Value::as_bool) != Some(false)
        } else {
            matches!(status, None | Some("OPEN" | "LEASED"))
        };
        if eligible && keys.len() < MAX_QUOTE_TARGETS {
            if let Some(key) = key(node, task_id, catalogue) {
                if seen.insert(key.clone()) {
                    keys.push(key);
                }
            }
        }
    });
    if keys.is_empty() {
        return false;
    }
    let targets = match tokio::time::timeout(
        Duration::from_millis(160),
        runtime.repository().point_quote_targets(&keys, now),
    )
    .await
    {
        Ok(Ok(targets)) if !targets.is_empty() => targets,
        _ => return false,
    };
    let targets_by_node: HashMap<(String, String), &str> = targets
        .iter()
        .filter_map(|target| {
            Some((
                key(target, None, catalogue)?,
                target.get("target_key")?.as_str()?,
            ))
        })
        .collect();
    let quote_request = json!({
        "user_id": member_id,
        "member_login": member_id,
        "targets": &targets,
    });
    let Some(response) = client.quotes(&quote_request).await else {
        return false;
    };
    if response.get("user_id").and_then(Value::as_str) != Some(member_id) {
        return false;
    }
    let Some(rows) = response.get("quotes").and_then(Value::as_array) else {
        return false;
    };
    let by_key: HashMap<&str, Value> = rows
        .iter()
        .filter_map(|row| Some((row.get("target_key")?.as_str()?, public_quote(row)?)))
        .collect();
    let mut attached = false;
    visit_nodes(payload, |node, task_id| {
        if let Some(quote) = key(node, task_id, catalogue)
            .and_then(|key| targets_by_node.get(&key))
            .and_then(|target_key| by_key.get(target_key))
        {
            node["reward_quote"] = quote.clone();
            attached = true;
        }
    });
    attached
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_quote_filters_internal_data_and_validates_timestamps() {
        let input = json!({
            "target_key": "node:task:node", "quoted_score": 21, "reward_tier": "HIGH_BOUNTY",
            "reward_badge": "High bounty", "quote_id": "qt_1", "cache_hit": false,
            "locked_at": "2026-12-30T00:00:00Z", "expires_at": "2026-12-30T03:00:00Z",
            "model_weights": [1, 2, 3]
        });
        let quote = public_quote(&input).expect("valid quote");
        assert_eq!(quote["expires_at"], "2026-12-30T03:00:00Z");
        assert!(quote["reward_highlight"]
            .as_str()
            .unwrap()
            .contains("HIGH_BOUNTY"));
        assert!(quote.get("model_weights").is_none());
        assert!(!REWARD_GUIDANCE.contains("Subtree"));
        assert!(!quote["reward_highlight"]
            .as_str()
            .unwrap()
            .contains("subtree cap"));
        let mut capped = input.clone();
        capped["score_hint"] = json!("base_quote_subject_to_subtree_cap");
        let display = public_quote(&capped).unwrap();
        assert_eq!(display["score_hint"], capped["score_hint"]);
        assert!(display["reward_highlight"]
            .as_str()
            .unwrap()
            .contains("subtree cap"));
        capped["score_hint"] = json!("internal");
        let hidden = public_quote(&capped).unwrap();
        assert!(hidden.get("score_hint").is_none());
        assert_eq!(hidden["reward_highlight"], quote["reward_highlight"]);
        let mut invalid = input;
        invalid["expires_at"] = json!("invalid");
        assert!(public_quote(&invalid).is_none());
    }

    #[test]
    fn nested_task_identity_reaches_only_node_rows() {
        let mut input = json!({"task":{"task_id":"A"}, "nodes":[{"node_id":"N"}],
            "failure_history":[{"task_id":"A", "node_id":"F"}]});
        visit_nodes(&mut input, |node, task_id| {
            if let Some((task, node_id)) = key(node, task_id, false) {
                node["quoted"] = json!(format!("{task}/{node_id}"));
            }
        });
        assert_eq!(input["nodes"][0]["quoted"], "A/N");
        assert!(input["failure_history"][0].get("quoted").is_none());
    }

    #[test]
    fn catalogue_uses_task_identity_without_fabricating_a_node_id() {
        let mut tasks = json!([{"task_id":"A","status":"ACTIVE"}]);
        visit_nodes(&mut tasks, |task, task_id| {
            let (task_id, node_id) = key(task, task_id, true).expect("catalogue target");
            assert_eq!(task_id, "A");
            assert!(node_id.is_empty());
        });
    }

    #[test]
    fn colon_bearing_ids_match_the_framed_points_target() {
        assert_eq!(
            pm_domain::points_proof_target_key("a:b", "c"),
            "node2:3:a:bc"
        );
        assert_ne!(
            pm_domain::points_proof_target_key("a:b", "c"),
            pm_domain::points_proof_target_key("a", "b:c")
        );
    }

    struct StubQuoteRepo {
        responses: std::sync::Mutex<std::collections::VecDeque<Option<Value>>>,
        calls: std::sync::atomic::AtomicUsize,
        delay: Duration,
    }

    impl StubQuoteRepo {
        fn constant(feature: Option<Value>, delay: Duration) -> Self {
            Self {
                responses: std::sync::Mutex::new(std::collections::VecDeque::from([feature])),
                calls: std::sync::atomic::AtomicUsize::new(0),
                delay,
            }
        }

        fn sequence(responses: Vec<Option<Value>>) -> Self {
            Self {
                responses: std::sync::Mutex::new(responses.into()),
                calls: std::sync::atomic::AtomicUsize::new(0),
                delay: Duration::ZERO,
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl pm_data::RuntimeSettingsRepository for StubQuoteRepo {
        async fn read_runtime_setting(
            &self,
            _name: &str,
        ) -> Result<Option<pm_domain::RuntimeSettingRecord>, pm_data::DataError> {
            Ok(None)
        }

        async fn read_runtime_settings(
            &self,
            _names: &[&str],
        ) -> Result<
            std::collections::BTreeMap<String, pm_domain::RuntimeSettingRecord>,
            pm_data::DataError,
        > {
            Ok(std::collections::BTreeMap::new())
        }

        async fn save_runtime_setting_cas(
            &self,
            name: &str,
            expected_version: i64,
            value_json: &str,
        ) -> Result<pm_domain::RuntimeSettingRecord, pm_data::DataError> {
            Ok(pm_domain::RuntimeSettingRecord {
                name: name.into(),
                value_json: value_json.into(),
                version: expected_version + 1,
            })
        }
    }

    #[async_trait::async_trait]
    impl pm_data::PointsRepository for StubQuoteRepo {
        async fn points_runtime_setting(
            &self,
        ) -> Result<Option<pm_domain::RuntimeSettingRecord>, pm_data::DataError> {
            Ok(None)
        }

        async fn point_quote_targets(
            &self,
            _keys: &[(String, String)],
            _now: f64,
        ) -> Result<Vec<Value>, pm_data::DataError> {
            Ok(Vec::new())
        }

        async fn point_confirmed_lease_quote_target(
            &self,
            _task_id: &str,
            _node_id: &str,
            _lease_epoch: i32,
            member_id: &str,
            _now: f64,
        ) -> Result<Option<pm_data::PointConfirmedLeaseQuoteTarget>, pm_data::DataError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            let mut guard = self.responses.lock().unwrap();
            let next = if guard.len() > 1 {
                guard.pop_front().flatten()
            } else {
                guard.front().cloned().flatten()
            };
            Ok(next.map(|target| pm_data::PointConfirmedLeaseQuoteTarget {
                member_id: member_id.trim().to_owned(),
                target,
            }))
        }

        async fn points_proof_reward(
            &self,
            _node: &str,
            _version: i32,
            _member: &str,
        ) -> Result<Option<Value>, pm_data::DataError> {
            Ok(None)
        }

        async fn next_points_claim(
            &self,
        ) -> Result<Option<pm_data::PendingPointsClaim>, pm_data::DataError> {
            Ok(None)
        }

        async fn park_rejected_points_claim(
            &self,
            _event_id: i64,
            _attempts: i32,
        ) -> Result<(), pm_data::DataError> {
            Ok(())
        }

        async fn complete_points_claim(
            &self,
            _event_id: i64,
            _decision: &Value,
        ) -> Result<(), pm_data::DataError> {
            Ok(())
        }

        async fn defer_points_claim(
            &self,
            _event_id: i64,
            _attempts: i32,
            _retry_after_secs: u64,
        ) -> Result<(), pm_data::DataError> {
            Ok(())
        }

        async fn points_settlement_cursor(
            &self,
            _window_start: &str,
            _roster_sha256: &str,
        ) -> Result<usize, pm_data::DataError> {
            Ok(0)
        }

        async fn advance_points_settlement_cursor(
            &self,
            _window_start: &str,
            _roster_sha256: &str,
            _next_worker: usize,
        ) -> Result<(), pm_data::DataError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn confirm_lease_quote_locks_and_sanitizes_matching_member_quote() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let target_key = pm_domain::points_proof_target_key("t1", "n1");
        let feature = json!({
            "target_type": "proof_node",
            "target_key": target_key,
            "task_id": "t1",
            "node_id": "n1",
            "difficulty": "hard",
            "stalled_hours": 2.5,
            "failed_attempts": 1,
            "blocked_descendants": 3,
            "parent_author": "bob",
            "lease_confirmed": true,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            crate::points::PointsServiceClient::new(&format!("http://{addr}"), "secret".into())
                .unwrap();
        let repo = std::sync::Arc::new(StubQuoteRepo::constant(Some(feature), Duration::ZERO));
        let runtime =
            PointsRuntime::new(repo, crate::points::ScoringMode::Microservice, Some(client));

        let expected_key = target_key.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            while !buf.ends_with(b"\r\n\r\n") {
                buf.push(stream.read_u8().await.unwrap());
            }
            let headers = String::from_utf8(buf).unwrap();
            assert!(headers.starts_with("POST /v1/quotes "));
            let len = headers
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let mut body = vec![0u8; len];
            stream.read_exact(&mut body).await.unwrap();
            let req: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(req["user_id"], "ada");
            assert_eq!(req["member_login"], "ada");
            assert_eq!(req["targets"][0]["lease_confirmed"], true);
            assert_eq!(req["targets"][0]["target_key"], expected_key);

            let resp_body = json!({
                "user_id": "ada",
                "quotes": [{
                    "target_key": expected_key,
                    "quoted_score": 18.5,
                    "reward_tier": "HIGH_BOUNTY",
                    "reward_badge": "High bounty",
                    "quote_id": "qt_locked_1",
                    "locked_at": "2027-01-02T00:00:00Z",
                    "expires_at": "2027-01-02T03:00:00Z",
                    "cache_hit": false,
                    "model_weights": [9, 9, 9]
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        let quote = confirm_lease_quote(
            &runtime,
            ConfirmedLeaseTarget {
                task_id: "t1",
                node_id: "n1",
                lease_epoch: 3,
                member_id: "ada",
                as_of: 100.0,
            },
        )
        .await
        .expect("confirmed lease quote");
        assert_eq!(quote["quote_id"], "qt_locked_1");
        assert_eq!(quote["quoted_score"], 18.5);
        assert_eq!(quote["reward_tier"], "HIGH_BOUNTY");
        assert!(quote.get("model_weights").is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn confirm_lease_quote_rejects_mismatched_user_id_legacy_mode_and_db_timeout() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let target_key = pm_domain::points_proof_target_key("t1", "n1");
        let feature = json!({
            "target_type": "proof_node",
            "target_key": target_key,
            "task_id": "t1",
            "node_id": "n1",
            "difficulty": "normal",
            "stalled_hours": 0.0,
            "failed_attempts": 0,
            "blocked_descendants": 0,
            "parent_author": null,
            "lease_confirmed": true,
        });

        // 1. Legacy mode returns None without contacting DB or HTTP.
        let legacy_client =
            crate::points::PointsServiceClient::new("http://127.0.0.1:1", "secret".into()).unwrap();
        let legacy_runtime = PointsRuntime::new(
            std::sync::Arc::new(StubQuoteRepo::constant(
                Some(feature.clone()),
                Duration::from_secs(2),
            )),
            crate::points::ScoringMode::Legacy,
            Some(legacy_client),
        );
        assert!(confirm_lease_quote(
            &legacy_runtime,
            ConfirmedLeaseTarget {
                task_id: "t1",
                node_id: "n1",
                lease_epoch: 1,
                member_id: "ada",
                as_of: 100.0,
            }
        )
        .await
        .is_none());

        // 2. DB timeout (>400ms) returns None promptly without HTTP call.
        let slow_client =
            crate::points::PointsServiceClient::new("http://127.0.0.1:1", "secret".into()).unwrap();
        let slow_runtime = PointsRuntime::new(
            std::sync::Arc::new(StubQuoteRepo::constant(
                Some(feature.clone()),
                Duration::from_millis(700),
            )),
            crate::points::ScoringMode::Microservice,
            Some(slow_client),
        );
        let started = std::time::Instant::now();
        assert!(confirm_lease_quote(
            &slow_runtime,
            ConfirmedLeaseTarget {
                task_id: "t1",
                node_id: "n1",
                lease_epoch: 1,
                member_id: "ada",
                as_of: 100.0,
            }
        )
        .await
        .is_none());
        assert!(started.elapsed() < Duration::from_millis(650));

        // 3. Response user_id mismatch returns None.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            crate::points::PointsServiceClient::new(&format!("http://{addr}"), "secret".into())
                .unwrap();
        let runtime = PointsRuntime::new(
            std::sync::Arc::new(StubQuoteRepo::constant(Some(feature), Duration::ZERO)),
            crate::points::ScoringMode::Microservice,
            Some(client),
        );
        let expected_key = target_key.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            while !buf.ends_with(b"\r\n\r\n") {
                buf.push(stream.read_u8().await.unwrap());
            }
            let headers = String::from_utf8(buf).unwrap();
            let len = headers
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let mut body = vec![0u8; len];
            stream.read_exact(&mut body).await.unwrap();
            let resp_body = json!({
                "user_id": "bob",
                "quotes": [{
                    "target_key": expected_key,
                    "quoted_score": 18.5,
                    "reward_tier": "HIGH_BOUNTY",
                    "reward_badge": "High bounty",
                    "quote_id": "qt_wrong_user",
                    "locked_at": "2027-01-02T00:00:00Z",
                    "expires_at": "2027-01-02T03:00:00Z",
                    "cache_hit": false
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });
        assert!(confirm_lease_quote(
            &runtime,
            ConfirmedLeaseTarget {
                task_id: "t1",
                node_id: "n1",
                lease_epoch: 1,
                member_id: "ada",
                as_of: 100.0,
            }
        )
        .await
        .is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn confirm_lease_quote_rechecks_pg_on_503_race_and_aborts_if_lease_becomes_invalid() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let target_key = pm_domain::points_proof_target_key("t1", "n1");
        let feature = json!({
            "target_type": "proof_node",
            "target_key": target_key,
            "task_id": "t1",
            "node_id": "n1",
            "difficulty": "hard",
            "stalled_hours": 1.0,
            "failed_attempts": 0,
            "blocked_descendants": 0,
            "parent_author": null,
            "lease_confirmed": true,
        });

        // Case 1: Lease disappears (expired / released / preempted) between attempt 1 (503
        // QUOTE_EXPIRED_DURING_PROMOTION) and attempt 2 -> MUST re-check PG and send ONLY 1 HTTP call!
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let http_hits = std::sync::Arc::new(AtomicUsize::new(0));
        let hits_clone = http_hits.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let mut buf = Vec::new();
            while !buf.ends_with(b"\r\n\r\n") {
                buf.push(stream.read_u8().await.unwrap());
            }
            let headers = String::from_utf8(buf).unwrap();
            let len = headers
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let mut body = vec![0u8; len];
            stream.read_exact(&mut body).await.unwrap();
            let resp_body = br#"{"detail":{"code":"QUOTE_EXPIRED_DURING_PROMOTION","retryable":true,"message":"retry"}}"#;
            let resp = format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp_body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            stream.write_all(resp_body).await.unwrap();

            // Must NOT receive a second HTTP request once PG rejects the lease on attempt 2!
            assert!(
                tokio::time::timeout(Duration::from_millis(80), listener.accept())
                    .await
                    .is_err(),
                "must not send 2nd HTTP /v1/quotes when lease expired/released/preempted before retry"
            );
        });

        let repo = std::sync::Arc::new(StubQuoteRepo::sequence(vec![Some(feature.clone()), None]));
        let client =
            crate::points::PointsServiceClient::new(&format!("http://{addr}"), "secret".into())
                .unwrap();
        let runtime = PointsRuntime::new(
            repo.clone(),
            crate::points::ScoringMode::Microservice,
            Some(client),
        );
        let result = confirm_lease_quote(
            &runtime,
            ConfirmedLeaseTarget {
                task_id: "t1",
                node_id: "n1",
                lease_epoch: 1,
                member_id: "ada",
                as_of: 100.0,
            },
        )
        .await;
        assert!(result.is_none());
        assert_eq!(
            repo.call_count(),
            2,
            "confirm_lease_quote must re-verify lease in PG before attempt 2"
        );
        assert_eq!(
            http_hits.load(Ordering::SeqCst),
            1,
            "only 1 HTTP request must be sent when PG lease check fails on retry"
        );
        assert!(
            runtime.client().unwrap().available(),
            "structured QUOTE_EXPIRED_DURING_PROMOTION must keep read_breaker healthy"
        );
        server.await.unwrap();

        // Case 2: Lease stays valid on PG re-check -> attempt 2 after QUOTE_EXPIRED_DURING_RENEWAL succeeds!
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let expected_key = target_key.clone();
        let server = tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                while !buf.ends_with(b"\r\n\r\n") {
                    buf.push(stream.read_u8().await.unwrap());
                }
                let headers = String::from_utf8(buf).unwrap();
                let len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let mut body = vec![0u8; len];
                stream.read_exact(&mut body).await.unwrap();
                if attempt == 0 {
                    let resp_body = br#"{"detail":{"code":"QUOTE_EXPIRED_DURING_RENEWAL","retryable":true,"message":"retry"}}"#;
                    let resp = format!(
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    stream.write_all(resp.as_bytes()).await.unwrap();
                    stream.write_all(resp_body).await.unwrap();
                } else {
                    let resp_body = json!({
                        "user_id": "ada",
                        "quotes": [{
                            "target_key": expected_key,
                            "quoted_score": 18.5,
                            "reward_tier": "HIGH_BOUNTY",
                            "reward_badge": "High bounty",
                            "quote_id": "qt_retry_ok",
                            "locked_at": "2027-01-02T00:00:00Z",
                            "expires_at": "2027-01-02T03:00:00Z",
                            "cache_hit": false
                        }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    stream.write_all(resp.as_bytes()).await.unwrap();
                }
            }
        });
        let repo = std::sync::Arc::new(StubQuoteRepo::sequence(vec![
            Some(feature.clone()),
            Some(feature),
        ]));
        let client =
            crate::points::PointsServiceClient::new(&format!("http://{addr}"), "secret".into())
                .unwrap();
        let runtime = PointsRuntime::new(
            repo.clone(),
            crate::points::ScoringMode::Microservice,
            Some(client),
        );
        let quote = confirm_lease_quote(
            &runtime,
            ConfirmedLeaseTarget {
                task_id: "t1",
                node_id: "n1",
                lease_epoch: 1,
                member_id: "ada",
                as_of: 100.0,
            },
        )
        .await
        .expect("attempt 2 must succeed after PG re-verification");
        assert_eq!(quote["quote_id"], "qt_retry_ok");
        assert_eq!(repo.call_count(), 2);
        server.await.unwrap();
    }
}
