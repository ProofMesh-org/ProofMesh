//! HTTP transport, enqueue acknowledgements, and status-driven plan cleanup.

use super::plans::{
    self, remove_same_host_plan, same_host_plan_path, scan_stale_same_host_plans_sync,
    write_same_host_lean_plan,
};
use super::{
    check_lean_body_size, check_pmev_dag_body_size, check_pmev_lean_body_size, lean_enqueue_body,
    runner, verify_signed_status_with_pmev_keys, ExternalVerifierApi, ExternalVerifierConfig,
    HttpExternalVerifier, Route, TrustedJobStatus, TrustedVerifierConfig, VerifierDagPayload,
    VerifierLeanPayload, VerifierRequestEnvelope, VerifierRunnerPayload, UNSENT_UPSTREAM,
};
use async_trait::async_trait;
use pm_domain::{DomainError, VERIFIER_CHANNEL_HEADER};
use serde_json::{json, Value};
use std::{collections::BTreeSet, time::Duration};

const MAX_RESPONSE_BYTES: usize = 262_144;
const MAX_ERROR_RESPONSE_BYTES: usize = 16 * 1024;
const PMEV_LARGE_ENQUEUE_TIMEOUT: Duration = Duration::from_secs(50);

/// Whitelist-sanitizes a short diagnostic string from an upstream verifier or
/// `pmev_gray_router.py` error envelope so raw submitted Lean code (`:=`,
/// multi-line snippets), host paths, or secrets can never be echoed back.
fn sanitize_verifier_error_detail(raw: Option<&str>, fallback: &str) -> String {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback.to_owned();
    };
    if text.len() > 240
        || text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        || text.contains(":=")
        || text.contains(pm_domain::PMEV_UNCOMMITTED_MARKER)
        || pm_domain::contains_unsafe_client_error_detail(text)
    {
        return fallback.to_owned();
    }
    text.to_owned()
}

// The router records a failed connect before replying. A lost reply may
// therefore be recovered from /status, but only for the same request. The
// busy codes and a bare 404 give no evidence about a prior enqueue.
fn route_unavailable(request: &VerifierRequestEnvelope, reply: &Value) -> DomainError {
    let unsent = reply["uncommitted"] == true && reply["request_id"] == request.request_id;
    if reply["error"] == "upstream_unavailable" {
        return DomainError::ServiceUnavailable(if unsent {
            UNSENT_UPSTREAM.into()
        } else {
            "external verifier unavailable".into()
        });
    }
    let detail = sanitize_verifier_error_detail(
        reply["detail"]
            .as_str()
            .or_else(|| reply["message"].as_str()),
        "PMEV grayscale verifier is temporarily unavailable",
    );
    pm_domain::format_pmev_unavailable_error(&detail, unsent)
}

impl HttpExternalVerifier {
    pub fn new(config: ExternalVerifierConfig) -> Result<Self, String> {
        if let Some(cfg) = &config.trusted {
            if cfg.required_modules.len() > 128
                || cfg
                    .required_modules
                    .iter()
                    .map(String::len)
                    .sum::<usize>()
                    .saturating_add(cfg.required_modules.len().saturating_sub(1))
                    > 8192
                || cfg
                    .required_modules
                    .iter()
                    .any(|name| pm_domain::validate_import_module(name).is_err())
            {
                return Err("invalid required modules".into());
            }
            if !cfg.required_modules.is_empty()
                && (cfg.capability != "lean4:l1" || cfg.same_host_plans.is_some())
            {
                return Err("required modules require data-only lean4:l1 verification".into());
            }
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|err| format!("failed to build external verifier HTTP client: {err}"))?;
        Ok(Self {
            http,
            config,
            terminal_token: None,
        })
    }

    /// Only the primary MCP bridge may opt into the internal router protocol.
    pub fn with_router_terminal_token(mut self, token: Option<String>) -> Result<Self, String> {
        let Some(token) = token.filter(|s| !s.is_empty()) else {
            return Ok(self);
        };
        let Some(cfg) = &self.config.trusted else {
            return Err("router notifications require a configured verifier".into());
        };
        if token == cfg.submit_token
            || token == cfg.receipt_key
            || cfg.pmev_receipt_keys.contains(&token)
            || cfg.fallback_receipt_keys.contains(&token)
            || !token.bytes().all(|c| c.is_ascii_graphic())
        {
            return Err("router notifications require a separate bearer token".into());
        }
        self.terminal_token = Some(token);
        Ok(self)
    }

    async fn read_bounded_bytes(
        mut response: reqwest::Response,
        limit: usize,
    ) -> Result<Vec<u8>, DomainError> {
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| DomainError::ServiceUnavailable("external verifier read failed".into()))?
        {
            if bytes.len().saturating_add(chunk.len()) > limit {
                return Err(DomainError::ServiceUnavailable(
                    "external verifier response exceeded size limit".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    async fn read_bounded_json(response: reqwest::Response) -> Result<Value, DomainError> {
        let bytes = Self::read_bounded_bytes(response, MAX_RESPONSE_BYTES).await?;
        serde_json::from_slice(&bytes)
            .map_err(|_| DomainError::Internal("external verifier returned invalid JSON".into()))
    }

    fn trusted(&self) -> Result<&TrustedVerifierConfig, DomainError> {
        self.config.trusted.as_ref().ok_or_else(|| {
            DomainError::ServiceUnavailable("trusted external verifier is not configured".into())
        })
    }

    async fn post_json(
        &self,
        url: &str,
        bearer: &str,
        body: &Value,
    ) -> Result<(u16, Value), DomainError> {
        self.post_json_with_options(url, bearer, body, Route::Default)
            .await
    }

    async fn post_json_with_options(
        &self,
        url: &str,
        bearer: &str,
        body: &Value,
        route: Route,
    ) -> Result<(u16, Value), DomainError> {
        let encoded = serde_json::to_vec(body)
            .map_err(|err| DomainError::Internal(format!("serialize verifier payload: {err}")))?;
        let mut req_builder = self
            .http
            .post(url)
            .bearer_auth(bearer)
            .header("content-type", "application/json");
        req_builder = match route {
            Route::Default => req_builder,
            Route::ResumablePrimary => req_builder.header("x-proofmesh-verifier-resume", "primary"),
            Route::Pmev => req_builder
                .header(VERIFIER_CHANNEL_HEADER, "pmev")
                .timeout(PMEV_LARGE_ENQUEUE_TIMEOUT),
        };
        let resp = match req_builder.body(encoded).send().await {
            Ok(resp) => resp,
            Err(send_err) => {
                if route == Route::Pmev {
                    return Err(pm_domain::format_pmev_unavailable_error(
                        if send_err.is_connect() {
                            "PMEV grayscale verifier endpoint unreachable"
                        } else {
                            "PMEV grayscale verifier request failed"
                        },
                        send_err.is_connect(),
                    ));
                }
                // An attempt to resume a deterministic primary ID could have
                // an earlier delivery. Only fresh drafts use this local fact.
                if send_err.is_connect()
                    && url.ends_with("/v1/enqueue-lean")
                    && body["request"]["capability"] == "lean4:l1-draft"
                {
                    return Err(DomainError::ServiceUnavailable(UNSENT_UPSTREAM.into()));
                }
                return Err(DomainError::ServiceUnavailable(
                    "external verifier request failed".into(),
                ));
            }
        };
        let status = resp.status().as_u16();
        if matches!(status, 200..=202) {
            let parsed = Self::read_bounded_json(resp).await?;
            return Ok((status, parsed));
        }
        // A missing job is the normal first lookup for a resumable approval.
        if status == 404 && url.ends_with("/v1/status") {
            return Ok((status, Value::Null));
        }
        // Read at most 16 KiB of error JSON so whitelisted protocol error codes
        // (`pmev_grayscale_unavailable`, `definitions_budget_exceeded`,
        // `manifest_rejected`) can be inspected without echoing raw source.
        let err_json = match Self::read_bounded_bytes(resp, MAX_ERROR_RESPONSE_BYTES).await {
            Ok(bytes) => serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            Err(_) => Value::Null,
        };
        tracing::warn!(status, "external verifier non-success response");
        Ok((status, err_json))
    }

    async fn enqueue_primary_lean(
        &self,
        payload: &VerifierLeanPayload,
        route: Route,
    ) -> Result<String, DomainError> {
        let cfg = self.trusted()?;
        // Draft jobs (`lean4:l1-draft`) always travel via data-only `/v1/enqueue-lean`
        // so they enter the unified server's in-memory draft queue instead of disk plans.
        if payload.request.capability != "lean4:l1-draft" {
            if let Some(local_plans) = &cfg.same_host_plans {
                let plan_path = write_same_host_lean_plan(local_plans, payload).await?;
                match self.post_primary_request(&payload.request, route).await {
                    Ok(status) => return Ok(status),
                    Err(err) => {
                        // Only delete immediately when the verifier definitively
                        // rejected the request. On ambiguous failure, keep
                        // `plan_path` for worker execution / periodic GC (`C-048`).
                        if matches!(err, DomainError::BadRequest(_) | DomainError::Conflict(_))
                            || super::is_confirmed_unsent(&err)
                        {
                            remove_same_host_plan(plan_path).await;
                        }
                        return Err(err);
                    }
                }
            }
        }
        let body = lean_enqueue_body(cfg, payload)?;
        self.post_enqueue_with_options("enqueue-lean", &payload.request, &body, route)
            .await
    }

    async fn post_primary_request(
        &self,
        request: &VerifierRequestEnvelope,
        route: Route,
    ) -> Result<String, DomainError> {
        let body = serde_json::to_value(request)
            .map_err(|err| DomainError::Internal(format!("serialize request: {err}")))?;
        self.post_enqueue_with_options("enqueue", request, &body, route)
            .await
    }

    pub(super) async fn post_enqueue(
        &self,
        endpoint: &str,
        request: &VerifierRequestEnvelope,
        body: &Value,
    ) -> Result<String, DomainError> {
        self.post_enqueue_with_options(endpoint, request, body, Route::Default)
            .await
    }

    pub(super) async fn post_enqueue_with_options(
        &self,
        endpoint: &str,
        request: &VerifierRequestEnvelope,
        body: &Value,
        route: Route,
    ) -> Result<String, DomainError> {
        let cfg = self.trusted()?;
        let url = format!("{}/v1/{endpoint}", cfg.url);
        let error = match self
            .post_json_with_options(&url, &cfg.submit_token, body, route)
            .await
        {
            Ok((200..=202, reply)) => {
                if let Some(status @ ("enqueued" | "replayed")) = reply["status"].as_str() {
                    if reply["request_id"] == request.request_id {
                        return Ok(status.to_owned());
                    }
                }
                DomainError::ServiceUnavailable("invalid verifier enqueue acknowledgement".into())
            }
            Ok((409, _)) => {
                return Err(DomainError::Conflict(
                    "external verifier request conflict".into(),
                ))
            }
            Ok((status @ (400 | 413 | 422), _))
                if route == Route::Pmev
                    && request.capability == "lean4:l1"
                    && request.request_id.starts_with(super::formal::PREFIX) =>
            {
                // A formal pilot write may still be in flight behind the router.
                // Probe below. Only a bound negative ack can release the reservation.
                pm_domain::format_pmev_unavailable_error(
                    &format!("PMEV formal enqueue unconfirmed (HTTP {status})"),
                    false,
                )
            }
            Ok((400 | 413 | 422, reply)) => {
                let raw_detail = reply["detail"]
                    .as_str()
                    .or_else(|| reply["message"].as_str());
                return Err(match reply["error"].as_str() {
                    Some(code) if code == pm_domain::DEFINITIONS_BUDGET_EXCEEDED_CODE => {
                        let detail = sanitize_verifier_error_detail(
                            raw_detail,
                            "definitions modules exceed 2 MiB grayscale budget",
                        );
                        DomainError::BadRequest(format!(
                            "{}: {detail}",
                            pm_domain::DEFINITIONS_BUDGET_EXCEEDED_CODE
                        ))
                    }
                    Some(code) if code == pm_domain::PMEV_MANIFEST_REJECTED_CODE => {
                        let detail = sanitize_verifier_error_detail(
                            raw_detail,
                            "DAG manifest or module failed Mode-M validation",
                        );
                        DomainError::BadRequest(format!(
                            "{}: {detail}",
                            pm_domain::PMEV_MANIFEST_REJECTED_CODE
                        ))
                    }
                    _ => DomainError::BadRequest(
                        "external verifier rejected verification request".into(),
                    ),
                });
            }
            Ok((429, reply))
                if request.capability == "lean4:l1-draft"
                    && route == Route::Default
                    && reply == json!({"error":"draft_queue_capacity_exceeded"}) =>
            {
                // The pinned PMV checks capacity before inserting a draft.
                return Err(DomainError::ServiceUnavailable(UNSENT_UPSTREAM.into()));
            }
            Ok((503, reply))
                if route == Route::Pmev
                    && matches!(
                        reply["error"].as_str(),
                        Some("busy" | "queue_busy" | "database_busy")
                    ) =>
            {
                pm_domain::format_pmev_unavailable_error(
                    "PMEV grayscale verifier is temporarily unavailable",
                    false,
                )
            }
            Ok((503, reply))
                if matches!(
                    reply["error"].as_str(),
                    Some(pm_domain::PMEV_GRAYSCALE_UNAVAILABLE_CODE | "upstream_unavailable")
                ) =>
            {
                let err = route_unavailable(request, &reply);
                if super::is_confirmed_unsent(&err) {
                    return Err(err);
                }
                err
            }
            Ok((status, _)) => {
                let error = DomainError::ServiceUnavailable(format!(
                    "external verifier enqueue failed with HTTP {status}"
                ));
                if status < 500 {
                    return Err(error);
                }
                error
            }
            Err(error) => {
                if super::is_confirmed_unsent(&error) {
                    return Err(error);
                }
                error
            }
        };
        // A lost response or proxy failure can hide a successful enqueue. Only
        // acknowledge it if the verifier confirms the original request binding.
        match self.probe_trusted_status(request).await {
            Ok(_) => Ok("enqueued".into()),
            Err(probe) if super::is_confirmed_unsent(&probe) => Err(probe),
            Err(_) => Err(error),
        }
    }
}

#[async_trait]
impl ExternalVerifierApi for HttpExternalVerifier {
    fn router_notifications(&self) -> bool {
        self.terminal_token.is_some()
    }

    async fn record_router_terminal(
        &self,
        request: &VerifierRequestEnvelope,
        status: &str,
        late: bool,
        refunded: bool,
    ) -> Result<(), DomainError> {
        let token = self.terminal_token.as_deref().ok_or_else(|| {
            DomainError::ServiceUnavailable("router notifications disabled".into())
        })?;
        let (code, reply) = self
            .post_json(
                &format!("{}/v1/record_terminal", self.trusted()?.url),
                token,
                &json!({
                    "request_id": request.request_id, "request": request, "status": status,
                    "late": late, "refunded": refunded,
                }),
            )
            .await?;
        if code != 200 || reply["ok"] != true || reply["request_id"] != request.request_id {
            return Err(DomainError::ServiceUnavailable(format!(
                "unconfirmed terminal notification (HTTP {code})"
            )));
        }
        Ok(())
    }

    fn trusted_scope(&self) -> Option<(&str, &str)> {
        self.config
            .trusted
            .as_ref()
            .map(|cfg| (cfg.capability.as_str(), cfg.environment_id.as_str()))
    }

    fn preflight_replan_payload(&self, payload: &VerifierLeanPayload) -> Result<(), DomainError> {
        let cfg = self.trusted()?;
        if let Some(local) = &cfg.same_host_plans {
            return plans::encode_same_host_lean_plan(local, payload).map(drop);
        }
        check_lean_body_size(&lean_enqueue_body(cfg, payload)?)
    }

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        self.enqueue_primary_lean(payload, Route::Default).await
    }

    async fn enqueue_resumable_primary_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        if payload.request.capability == "lean4:l1-draft" || payload.allow_sorry {
            return Err(DomainError::BadRequest(
                "resumable primary dispatch requires a formal request".into(),
            ));
        }
        self.enqueue_primary_lean(payload, Route::ResumablePrimary)
            .await
    }

    async fn enqueue_pmev_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        let cfg = self.trusted()?;
        let body = lean_enqueue_body(cfg, payload)?;
        check_pmev_lean_body_size(&body)?;
        self.post_enqueue_with_options("enqueue-lean", &payload.request, &body, Route::Pmev)
            .await
    }

    async fn enqueue_trusted_dag(
        &self,
        payload: &VerifierDagPayload,
    ) -> Result<String, DomainError> {
        let _cfg = self.trusted()?;
        check_pmev_dag_body_size(payload)?;
        let body = serde_json::to_value(payload)
            .map_err(|err| DomainError::Internal(format!("serialize DAG payload: {err}")))?;
        self.post_enqueue_with_options("enqueue-dag", &payload.request, &body, Route::Pmev)
            .await
    }

    async fn enqueue_trusted_runner(
        &self,
        payload: &VerifierRunnerPayload,
    ) -> Result<String, DomainError> {
        runner::enqueue_trusted_runner(self, payload).await
    }

    async fn enqueue_trusted_request(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        self.post_primary_request(request, Route::Default).await
    }

    fn lean_replay_scope(&self) -> Value {
        let Some(cfg) = &self.config.trusted else {
            return Value::Null;
        };
        let plan = cfg.same_host_plans.as_ref().map(|p| {
            json!([
                p.revision,
                p.toolchain,
                p.manifest_sha256,
                p.timeout_secs,
                p.memory_mb
            ])
        });
        json!([cfg.worker_id, cfg.required_modules, plan])
    }

    async fn poll_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        let result = self.probe_trusted_status(request).await;
        if matches!(result, Err(DomainError::NotFound(_))) {
            if let Some(local_plans) = &self.trusted()?.same_host_plans {
                remove_same_host_plan(same_host_plan_path(
                    &local_plans.plans_dir,
                    &request.request_id,
                ))
                .await;
            }
        }
        result
    }

    async fn probe_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        let cfg = self.trusted()?;
        let (status, reply) = self
            .post_json(
                &format!("{}/v1/status", cfg.url),
                &cfg.submit_token,
                &json!({ "request_id": request.request_id }),
            )
            .await?;
        match status {
            200 => {}
            404 => {
                return Err(DomainError::NotFound(
                    "external verifier request not found".into(),
                ));
            }
            503 if matches!(
                reply["error"].as_str(),
                Some(pm_domain::PMEV_GRAYSCALE_UNAVAILABLE_CODE | "upstream_unavailable")
            ) =>
            {
                return Err(route_unavailable(request, &reply));
            }
            _ => {
                return Err(DomainError::ServiceUnavailable(format!(
                    "external verifier status failed with HTTP {status}"
                )));
            }
        }
        if self.router_notifications() && request.capability == "lean4:l1-draft" {
            let draft = &reply["draft_result"];
            if !draft.is_null()
                && (reply["state"] != "completed"
                    || !draft["failure_class"].is_null() && !draft["failure_class"].is_string()
                    || !draft["detail"].is_null() && !draft["detail"].is_string())
            {
                return Err(DomainError::Internal("invalid draft status fields".into()));
            }
        }
        let mut keys = Vec::with_capacity(1 + cfg.fallback_receipt_keys.len());
        keys.push(cfg.receipt_key.as_str());
        for fallback in &cfg.fallback_receipt_keys {
            keys.push(fallback.as_str());
        }
        let pmev_keys: Vec<&str> = cfg.pmev_receipt_keys.iter().map(String::as_str).collect();
        let parsed = verify_signed_status_with_pmev_keys(
            &reply,
            request,
            &keys,
            &pmev_keys,
            &cfg.worker_id,
        )?;
        if matches!(
            parsed,
            TrustedJobStatus::Completed { .. }
                | TrustedJobStatus::DraftCompleted { .. }
                | TrustedJobStatus::Exhausted
                | TrustedJobStatus::ExhaustedWithDetails { .. }
        ) {
            if let Some(local_plans) = &cfg.same_host_plans {
                remove_same_host_plan(same_host_plan_path(
                    &local_plans.plans_dir,
                    &request.request_id,
                ))
                .await;
            }
        }
        Ok(parsed)
    }

    async fn sweep_stale_same_host_plans(
        &self,
        max_age: Duration,
        protected: BTreeSet<String>,
    ) -> usize {
        let Some(plans_dir) = self
            .config
            .trusted
            .as_ref()
            .and_then(|cfg| cfg.same_host_plans.as_ref())
            .map(|local| local.plans_dir.clone())
        else {
            return 0;
        };
        let scan_dir = plans_dir.clone();
        let Ok((scan, protected)) = tokio::task::spawn_blocking(move || {
            let protected_paths = protected
                .iter()
                .map(|id| same_host_plan_path(&scan_dir, id))
                .collect();
            let scan = scan_stale_same_host_plans_sync(&scan_dir, max_age, &protected_paths);
            (scan, protected)
        })
        .await
        else {
            return 0;
        };
        let mut removed = scan.removed_immediately;
        for (path, request) in scan.candidates {
            // Ignore a mismatched duplicate file too: polling a terminal
            // request can remove the canonical plan as a side effect.
            if protected.contains(&request.request_id) {
                continue;
            }
            let terminal_or_missing = match self.probe_trusted_status(&request).await {
                Err(DomainError::NotFound(_)) => true,
                Ok(
                    TrustedJobStatus::Completed { .. }
                    | TrustedJobStatus::DraftCompleted { .. }
                    | TrustedJobStatus::Exhausted
                    | TrustedJobStatus::ExhaustedWithDetails { .. },
                ) => true,
                Ok(TrustedJobStatus::Pending { .. }) | Err(_) => false,
            };
            if terminal_or_missing {
                let expected = same_host_plan_path(&plans_dir, &request.request_id);
                if path != expected {
                    if remove_same_host_plan(path).await {
                        removed += 1;
                    }
                } else if !path.exists() || remove_same_host_plan(path).await {
                    removed += 1;
                }
            }
        }
        removed
    }
}
