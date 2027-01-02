mod refutation;

use super::*;
use pm_domain::{SubmissionExternalJobSnapshot, SubmissionReceiptKey};
use sha2::{Digest, Sha256};

/// Generous pre-filter on settled decomposition readbacks so weeks-old
/// historical `get_verification_job` lookups skip PG completely while leaving
/// ample headroom above NTP clock skew for PG's authoritative 120s freshness
/// check (`lease_clock::lease_now`).
const MAX_READBACK_QUOTE_PREFILTER_SECS: f64 = 900.0;

fn member_matches(left: Option<&str>, right: Option<&str>) -> bool {
    match (
        left.map(str::trim).filter(|s| !s.is_empty()),
        right.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

struct PolledDecompositionQuote {
    did_commit: bool,
    kept_quote_checked: bool,
    confirmed_kept_quote: Option<(Value, f64)>,
}

pub(super) fn job_readable(
    session: &McpSession,
    member: Option<&str>,
    instance: Option<&str>,
) -> bool {
    let same = session.auth.member_id.as_deref() == member;
    if let Some(inst) = session.instance_session.as_deref() {
        return instance == Some(inst) && same;
    }
    let role = session.auth.primary_role.as_deref().unwrap_or("");
    role == "admin" || (matches!(role, "planner" | "prover") && same)
}

pub(super) fn authorize_verification_job(
    session: &McpSession,
    job: &PublicVerificationJobRecord,
) -> Result<(), (i64, String)> {
    let allowed = job_readable(
        session,
        job.authenticated_member.as_deref(),
        job.instance_session.as_deref(),
    );
    if !allowed {
        return Err((-32003, VERIFICATION_JOB_PRIVATE_DENIAL.to_string()));
    }
    Ok(())
}

pub(super) const MAX_VERIFICATION_JOB_REFS_PER_ROW: usize = 32;
pub(super) const MAX_VERIFICATION_JOB_REFS_PER_TASK: usize = 128;

pub(super) fn collect_verification_job_ids(
    text: &str,
    ids: &mut BTreeSet<String>,
    limit: usize,
) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    for (start, _) in text.match_indices("vj_") {
        let end = start + 35;
        let Some(id) = text.get(start..end) else {
            continue;
        };
        if !id[3..]
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            || text[..start].chars().next_back().is_some_and(word)
            || text[end..].chars().next().is_some_and(word)
            || ids.contains(id)
        {
            continue;
        }
        if ids.len() == limit {
            return true;
        }
        ids.insert(id.to_owned());
    }
    false
}

pub(super) fn visible_cache<'a>(
    rows: &'a [&'a OverviewNegativeCacheRecord],
) -> impl Iterator<Item = &'a OverviewNegativeCacheRecord> {
    let mut seen = BTreeSet::new();
    rows.iter()
        .copied()
        .filter(move |row| {
            seen.insert((
                &row.failure_class,
                clean_peer_text(&row.strategy_fingerprint),
            ))
        })
        .take(4)
}

pub(super) fn overview_job_ids(bundle: &TaskOverviewBundle) -> BTreeSet<String> {
    let latest: BTreeSet<_> = bundle.failure_history.iter().map(|r| r.latest_id).collect();
    let mut cache = BTreeMap::<&str, Vec<_>>::new();
    for row in &bundle.negative_cache {
        cache.entry(&row.node_id).or_default().push(row);
    }
    let displayed = bundle
        .nodes
        .iter()
        .filter_map(|n| cache.get(n.node_id.as_str()))
        .flat_map(|rows| visible_cache(rows));
    let summaries = bundle
        .negative_cache
        .iter()
        .filter(|row| latest.contains(&row.id));
    bounded_job_ids(
        displayed
            .chain(summaries)
            .flat_map(|row| negative_cache_verification_job_ids(row).0),
    )
}

pub(super) fn bounded_job_ids(ids: impl Iterator<Item = String>) -> BTreeSet<String> {
    let mut batch = BTreeSet::new();
    for id in ids {
        batch.insert(id);
        if batch.len() == MAX_VERIFICATION_JOB_REFS_PER_TASK {
            break;
        }
    }
    batch
}

pub(super) fn collect_visible_ids(value: &Value, ids: &mut BTreeSet<String>) -> bool {
    match value {
        Value::String(text) => {
            collect_verification_job_ids(text, ids, MAX_VERIFICATION_JOB_REFS_PER_ROW)
        }
        Value::Array(items) => items.iter().any(|v| collect_visible_ids(v, ids)),
        Value::Object(fields) => fields.values().any(|v| collect_visible_ids(v, ids)),
        _ => false,
    }
}

pub(super) fn negative_cache_verification_job_ids(
    row: &OverviewNegativeCacheRecord,
) -> (BTreeSet<String>, bool) {
    let mut ids = BTreeSet::new();
    let mut truncated = false;
    for field in [
        &row.strategy_fingerprint,
        &row.tried_approach,
        &row.lean_error_digest,
        &row.verifiable_fact,
        &row.recommended_action,
        &row.compiler_fact,
        &row.compiler_digest,
    ] {
        if collect_verification_job_ids(field, &mut ids, MAX_VERIFICATION_JOB_REFS_PER_ROW) {
            truncated = true;
            break;
        }
    }
    (ids, truncated)
}

pub(super) fn verification_job_refs(
    row: &OverviewNegativeCacheRecord,
    access: &BTreeMap<String, bool>,
) -> (Vec<Value>, bool) {
    project_job_refs(negative_cache_verification_job_ids(row), access)
}

pub(super) fn project_job_refs(
    (ids, mut truncated): (BTreeSet<String>, bool),
    access: &BTreeMap<String, bool>,
) -> (Vec<Value>, bool) {
    let refs: Vec<Value> = ids
        .iter()
        .filter_map(|job_id| {
            access.get(job_id).map(|caller_readable| {
                json!({
                    "job_id": job_id,
                    "caller_readable": caller_readable,
                })
            })
        })
        .collect();
    if refs.len() != ids.len() {
        truncated = true;
    }
    (refs, truncated)
}

fn structured_checkpoint_has_code(obj: &Map<String, Value>) -> bool {
    let nonempty = |key: &str| {
        obj.get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    };
    nonempty("partial_code") || nonempty("helpers")
}

pub(super) fn annotate_empty_checkpoint(payload: &mut Value) {
    // Structured checkpoints store note/partial_code/helpers as JSON.
    // A nonempty serialized note is not a reusable proof prefix.
    let raw = payload
        .get("draft_checkpoint")
        .and_then(Value::as_str)
        .unwrap_or("");
    let structured = serde_json::from_str::<Value>(raw).ok();
    let has_code = match structured.as_ref().and_then(Value::as_object) {
        Some(obj)
            if obj.contains_key("partial_code")
                || obj.contains_key("helpers")
                || obj.contains_key("note") =>
        {
            structured_checkpoint_has_code(obj)
        }
        _ => !raw.trim().is_empty(),
    };
    if !has_code {
        payload["checkpoint_note"] = json!(EMPTY_CHECKPOINT_NOTE);
    }
}

pub(super) fn verification_job_payload(job: &PublicVerificationJobRecord, now: f64) -> Value {
    let mut parsed_result = job
        .result_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    if let Some(Value::Object(ref mut map)) = parsed_result {
        if !job.explicit_submission {
            map.remove("submission_id");
        }
        if let Some(ok) = map.get("ok").and_then(Value::as_bool) {
            let error_code = if ok {
                Value::Null
            } else {
                // Preserve specific Host failures that the legacy execution
                // class mapping would otherwise misreport as a compile error.
                let code = map
                    .get("error_code")
                    .and_then(Value::as_str)
                    .filter(|code| {
                        pm_domain::is_replan_verification_job(&job.operation)
                            || (matches!(
                                job.operation.as_str(),
                                "verify_refutation" | "submit_proof"
                            ) && *code == "CORRUPT_PAYLOAD")
                    })
                    .unwrap_or_else(|| {
                        crate::verifier::verification_error_code(
                            map.get("execution_class").and_then(Value::as_str),
                        )
                    });
                Value::String(code.into())
            };
            let retryable = match map.get("retryable") {
                Some(Value::Bool(b)) => *b,
                Some(Value::Number(n)) => {
                    n.as_i64().is_some_and(|i| i != 0)
                        || n.as_u64().is_some_and(|u| u != 0)
                        || n.as_f64().is_some_and(|f| f != 0.0)
                }
                _ => false,
            };
            let peak_rss = map
                .get("peak_rss_mb")
                .and_then(Value::as_f64)
                .and_then(serde_json::Number::from_f64)
                .map(Value::Number)
                .unwrap_or(Value::Null);
            let resource_limits = map
                .get("resource_limits")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            map.insert("error_code".into(), error_code);
            map.insert("retryable".into(), Value::Bool(retryable));
            for name in [
                "queue_wait_ms",
                "compile_ms",
                "memory_signal",
                "memory_limit_mb",
            ] {
                map.entry(name).or_insert(Value::Null);
            }
            map.insert("peak_rss_mb".into(), peak_rss);
            map.insert("resource_limits".into(), resource_limits);
        }
        project_probe_timeout(&job.operation, &job.status, job.pending, map);
    }
    let phase = if job.pending {
        match job.remote_state.as_deref() {
            Some("leased") => "running",
            _ => "queued",
        }
    } else if parsed_result.as_ref().is_some_and(|r| r["ok"] == true) {
        "succeeded"
    } else {
        "failed"
    };
    let end_ms = job.settled_at_ms.unwrap_or((now * 1000.) as u64);
    let queue_wait_ms = if job.pending {
        job.live_queue_wait_ms
    } else {
        parsed_result
            .as_ref()
            .and_then(|result| result["queue_wait_ms"].as_u64())
    };
    json!({
        "job_id": job.job_id,
        "status": job.status,
        "phase": phase,
        "remote_state": job.remote_state,
        "queue_wait_ms": queue_wait_ms,
        "elapsed_ms": job.created_at_ms.map(|start| end_ms.saturating_sub(start)),
        "pending": job.pending,
        "operation": job.operation,
        "node_id": job.node_id,
        "node_version": job.node_version,
        "lease_epoch": job.lease_epoch,
        "submission_id": job.submission_id,
        "result": parsed_result,
    })
}

/// Delivery operation shared by HTTP (`POST /api/verification-jobs`) and MCP
/// (`submit_proof` with final, draft or refutation mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofDeliveryOperation {
    SubmitProof,
    VerifyDraft,
    VerifyRefutation,
}

impl ProofDeliveryOperation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SubmitProof => "submit_proof",
            Self::VerifyDraft => "verify_draft",
            Self::VerifyRefutation => "verify_refutation",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        match raw {
            "submit_proof" => Ok(Self::SubmitProof),
            "verify_draft" => Ok(Self::VerifyDraft),
            "verify_refutation" => Ok(Self::VerifyRefutation),
            _ => Err(DomainError::BadRequest(
                "operation must be verify_draft, verify_refutation or submit_proof".into(),
            )),
        }
    }
}

/// Protocol-independent strongly-typed proof delivery command shared by the
/// HTTP REST endpoint (`POST /api/verification-jobs`) and MCP `tools/call`
/// (`submit_proof` / `verify_draft`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofDeliveryCommand {
    pub operation: ProofDeliveryOperation,
    pub node_id: String,
    pub proof_body: String,
    pub helpers: String,
    pub imports: Option<Vec<String>>,
    pub verifier_channel: pm_domain::VerifierChannel,
    pub modules: Option<Vec<pm_domain::PmevRawModuleInput>>,
    pub auto_narrow_init: bool,
    pub agent_id: Option<String>,
    pub lease_epoch: Option<i32>,
    pub submission_id: Option<String>,
    pub tokens_used: Option<i64>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
}

/// Decodes raw JSON arguments from either HTTP (`POST /api/verification-jobs`)
/// or MCP (`submit_proof` / `verify_draft`) into a strongly-typed
/// [`ProofDeliveryCommand`].
pub(super) fn decode_proof_delivery_command(
    operation: ProofDeliveryOperation,
    args: &Value,
) -> Result<ProofDeliveryCommand, NativeToolError> {
    if operation == ProofDeliveryOperation::VerifyRefutation {
        refutation::check_arguments(args)?;
    }
    let node_id = required_str(args, "node_id")?.to_string();
    let has_modules_field = args.get("modules").is_some_and(|v| !v.is_null());
    if has_modules_field && operation != ProofDeliveryOperation::VerifyDraft {
        return Err(DomainError::BadRequest("multi-file modules are draft-only".into()).into());
    }
    let raw_channel = match args.get("verifier_channel") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.trim()),
        Some(_) => {
            return Err(DomainError::BadRequest("verifier_channel must be a string".into()).into());
        }
    };
    let verifier_channel =
        pm_domain::VerifierChannel::parse_optional(raw_channel, has_modules_field)?;
    let modules = if has_modules_field {
        let arr = args
            .get("modules")
            .and_then(Value::as_array)
            .ok_or_else(|| DomainError::BadRequest("modules must be an array".into()))?;
        if arr.is_empty() || arr.len() > pm_domain::MAX_PMEV_DAG_MODULES {
            return Err(DomainError::BadRequest(format!(
                "modules must contain between 1 and {} entries",
                pm_domain::MAX_PMEV_DAG_MODULES
            ))
            .into());
        }
        let mut parsed_modules = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            let parsed: pm_domain::PmevRawModuleInput = serde_json::from_value(item.clone())
                .map_err(|err| {
                    DomainError::BadRequest(format!("invalid modules[{idx}] entry: {err}"))
                })?;
            parsed_modules.push(parsed);
        }
        Some(parsed_modules)
    } else {
        None
    };

    let proof_body = if modules.is_some() {
        match args.get("proof_body") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err((-32602, "proof_body must be a string".into()).into()),
        }
    } else {
        required_str(args, "proof_body")?.to_string()
    };
    let helpers = optional_str(args, "helpers").unwrap_or("").to_string();
    let imports = if args.get("imports").is_some_and(|v| !v.is_null()) {
        Some(optional_str_list(args, "imports")?)
    } else {
        None
    };
    let auto_narrow_init = optional_bool(args, "auto_narrow_init")?.unwrap_or(false);
    if auto_narrow_init
        && (operation != ProofDeliveryOperation::VerifyDraft
            || imports.is_some()
            || modules.is_some())
    {
        return Err(DomainError::BadRequest(
            "auto_narrow_init requires a single-file draft with imports omitted".into(),
        )
        .into());
    }
    let agent_id = match args.get("agent_id") {
        None => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(_) => return Err((-32602, "agent_id must be a string".into()).into()),
    };
    let lease_epoch = optional_i32(args, "lease_epoch")?;
    let submission_id = optional_str(args, "submission_id").map(str::to_string);
    let tokens_used = optional_i64(args, "tokens_used")?;
    let input_tokens = optional_i64(args, "input_tokens")?;
    let output_tokens = optional_i64(args, "output_tokens")?;

    Ok(ProofDeliveryCommand {
        operation,
        node_id,
        proof_body,
        helpers,
        imports,
        verifier_channel,
        modules,
        auto_narrow_init,
        agent_id,
        lease_epoch,
        submission_id,
        tokens_used,
        input_tokens,
        output_tokens,
    })
}

fn resolve_delivery_agent_id(
    session: &McpSession,
    supplied: Option<&str>,
) -> Result<String, (i64, String)> {
    if let Some(ref inst_agent) = session.auth.agent_id {
        if let Some(supplied_str) = supplied {
            if supplied_str != inst_agent {
                return Err((
                    -32003,
                    "agent_id does not match this Prover instance".into(),
                ));
            }
        }
        return Ok(inst_agent.clone());
    }
    let agent = match supplied {
        Some(s) => s,
        None => match session.auth.member_id.as_deref() {
            Some(m) => m,
            None => return Err((-32602, "agent_id is required".into())),
        },
    };
    if let Some(ref member_id) = session.auth.member_id {
        let prefix = format!("{member_id}:");
        if agent != member_id && !agent.starts_with(&prefix) {
            return Err((
                -32003,
                "agent_id does not belong to authenticated member".into(),
            ));
        }
    }
    Ok(agent.to_string())
}

impl<R: NodeWriteRepository + McpProverRepository> McpService<R> {
    /// Enqueue a verification job through the HTTP REST endpoint
    /// (`POST /api/verification-jobs`): decodes HTTP wire JSON into a typed
    /// [`ProofDeliveryCommand`] and delegates to [`Self::deliver_proof`].
    pub async fn enqueue_verification_job_http(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, DomainError> {
        let clock = DispatchClock::new(now);
        if session.is_verifier_role() {
            return Err(DomainError::Forbidden(
                "verifier role restricted to worker endpoints".into(),
            ));
        }
        let Some(obj) = args.as_object() else {
            return Err(DomainError::BadRequest(
                "invalid verification job arguments".into(),
            ));
        };
        const ALLOWED_KEYS: &[&str] = &[
            "operation",
            "node_id",
            "agent_id",
            "proof_body",
            "helpers",
            "lease_epoch",
            "submission_id",
            "tokens_used",
            "input_tokens",
            "output_tokens",
            "imports",
            "auto_narrow_init",
            "verifier_channel",
            "modules",
        ];
        if obj.keys().any(|k| !ALLOWED_KEYS.contains(&k.as_str())) {
            return Err(DomainError::BadRequest(
                "invalid verification job arguments".into(),
            ));
        }
        let operation = ProofDeliveryOperation::parse(
            obj.get("operation").and_then(Value::as_str).unwrap_or(""),
        )?;
        let command =
            decode_proof_delivery_command(operation, args).map_err(native_error_to_domain)?;
        self.deliver_proof(session, command, clock)
            .await
            .map_err(native_error_to_domain)
    }

    /// Fetch a verification job through the HTTP REST endpoint
    /// (`GET /api/verification-jobs/{job_id}`), delegating to the shared
    /// [`Self::read_verification_job`] service path.
    pub async fn get_verification_job_http(
        &self,
        session: &McpSession,
        job_id: &str,
        now: f64,
    ) -> Result<Value, DomainError> {
        let clock = DispatchClock::new(now);
        if session.is_verifier_role() {
            return Err(DomainError::Forbidden(
                "verifier role restricted to worker endpoints".into(),
            ));
        }
        self.read_verification_job(session, job_id, clock, false)
            .await
            .map_err(native_error_to_domain)
    }

    /// Shared strongly-typed verification-job readback executed by both HTTP
    /// (`GET /api/verification-jobs/{job_id}`) and MCP (`get_verification_job`).
    pub(super) async fn read_verification_job(
        &self,
        session: &McpSession,
        job_id: &str,
        clock: DispatchClock,
        include_refutation_source: bool,
    ) -> Result<Value, NativeToolError> {
        // Authorize against the stored DB row FIRST before triggering any
        // outbound external verifier poll or state settlement.
        let stored = self
            .repo
            .get_verification_job(job_id, clock.now())
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound("verification job not found".into()))?;
        authorize_verification_job(session, &stored)?;
        if include_refutation_source {
            return self.read_refutation_evidence(&stored, clock.now()).await;
        }
        let (job, polled_quote) = if stored.pending {
            if let Some(verifier) = &self.config.external_verifier {
                match verifier
                    .poll_mcp_job_with_status(job_id, clock.now())
                    .await?
                {
                    Some(polled) => (
                        polled.record,
                        Some(PolledDecompositionQuote {
                            did_commit: polled.did_commit,
                            kept_quote_checked: polled.kept_quote_checked,
                            confirmed_kept_quote: polled.confirmed_kept_quote,
                        }),
                    ),
                    None => (stored, None),
                }
            } else {
                (stored, None)
            }
        } else {
            (stored, None)
        };
        let payload = self
            .with_proof_quota(session, verification_job_payload(&job, clock.now()))
            .await?;
        Ok(self
            .with_verification_job_reward(session, &job, payload, clock.now(), polled_quote)
            .await)
    }

    async fn with_verification_job_reward(
        &self,
        session: &McpSession,
        job: &PublicVerificationJobRecord,
        mut payload: Value,
        as_of: f64,
        polled_quote: Option<PolledDecompositionQuote>,
    ) -> Value {
        if job.operation == "submit_proof" {
            let verified = payload.pointer("/result/ok").and_then(Value::as_bool) == Some(true);
            return self
                .with_proof_reward(
                    session,
                    (
                        &job.node_id,
                        job.node_version,
                        job.authenticated_member.as_deref(),
                    ),
                    job.pending,
                    verified,
                    payload,
                )
                .await;
        }
        if !matches!(
            job.operation.as_str(),
            "submit_skeleton" | "submit_refinement"
        ) || job.pending
            || !session.reward_mode().await
        {
            return payload;
        }
        // Only the authenticated owner of the decomposition job may receive
        // personal reward quotes on readback (never leak to admin readers).
        if !member_matches(
            session.auth.member_id.as_deref(),
            job.authenticated_member.as_deref(),
        ) {
            return payload;
        }
        let Some(result) = payload.get("result") else {
            return payload;
        };
        if result.get("ok") != Some(&Value::Bool(true)) {
            return payload;
        }
        if crate::reward_quotes::is_replayed_decomposition_result(result) {
            return payload;
        }
        let Some(settled_at_ms) = job.settled_at_ms else {
            return payload;
        };
        if !as_of.is_finite() || as_of < 0.0 {
            return payload;
        }
        let Some(kept_pointer) = crate::reward_quotes::kept_claim_pointer(&payload, "/result")
        else {
            return payload;
        };
        let did_commit = polled_quote.as_ref().is_some_and(|p| p.did_commit);
        if let Some(polled) = polled_quote {
            if polled.kept_quote_checked {
                if let Some((quote, quote_as_of)) = polled.confirmed_kept_quote {
                    crate::reward_quotes::apply_confirmed_lease_quote(
                        &mut payload,
                        kept_pointer,
                        quote,
                        quote_as_of,
                    );
                }
                return payload;
            }
        }
        // Short-circuit obviously historical readbacks without touching PG,
        // while deferring recent/skewed readbacks to PG's authoritative 120s
        // `lease_clock::lease_now` check.
        let settled_secs = (settled_at_ms as f64) / 1000.0;
        if !did_commit && as_of - settled_secs > MAX_READBACK_QUOTE_PREFILTER_SECS {
            return payload;
        }
        crate::reward_quotes::attach_confirmed_lease_reward_if_quoted(
            session.points.as_deref(),
            session.auth.member_id.as_deref(),
            &mut payload,
            kept_pointer,
            "LEASED",
            "lease_epoch",
            as_of,
        )
        .await;
        payload
    }

    async fn with_proof_reward(
        &self,
        session: &McpSession,
        (node_id, node_version, member): (&str, i32, Option<&str>),
        pending: bool,
        verified: bool,
        mut payload: Value,
    ) -> Value {
        if !(pending || verified) || !session.reward_mode().await {
            return payload;
        }
        if pending {
            payload["reward_settlement"] = json!(
                "Verification is pending. Check get_verification_job for the outcome and any points award."
            );
        } else if let (Some(points), Some(member)) = (session.points.as_deref(), member) {
            if let Some(reward) = points.proof_reward(node_id, node_version, member).await {
                payload["reward_settlement"] = reward;
            }
        }
        payload
    }

    pub(super) async fn job_access(
        &self,
        session: &McpSession,
        ids: BTreeSet<String>,
    ) -> BTreeMap<String, bool> {
        if ids.is_empty() {
            return BTreeMap::new();
        }
        let ids: Vec<_> = ids.into_iter().collect();
        // A lookup failure must not turn an already committed claim into an error.
        // Absent access entries are disclosed as truncated, never as unreadable.
        let Ok(owners) = self.repo.verification_job_owners(&ids).await else {
            return BTreeMap::new();
        };
        let mut access: BTreeMap<_, _> = ids.into_iter().map(|id| (id, false)).collect();
        for owner in owners {
            access.insert(
                owner.job_id,
                job_readable(
                    session,
                    owner.authenticated_member.as_deref(),
                    owner.instance_session.as_deref(),
                ),
            );
        }
        access
    }

    pub(super) async fn verification_job_access_for_overview(
        &self,
        session: &McpSession,
        bundle: &TaskOverviewBundle,
    ) -> BTreeMap<String, bool> {
        self.job_access(session, overview_job_ids(bundle)).await
    }

    /// Scan only caller-visible text. Never expose an id obtained from a private row.
    pub async fn annotate_handoffs(&self, session: &McpSession, rows: &mut [Value]) {
        let refs: Vec<_> = rows
            .iter()
            .map(|row| {
                let mut ids = BTreeSet::new();
                let truncated = collect_visible_ids(row, &mut ids);
                (ids, truncated)
            })
            .collect();
        let ids = bounded_job_ids(refs.iter().flat_map(|(ids, _)| ids.iter().cloned()));
        let access = self.job_access(session, ids).await;
        for (row, row_refs) in rows.iter_mut().zip(refs) {
            if !row.is_object() || row_refs.0.is_empty() {
                continue;
            }
            let (refs, truncated) = project_job_refs(row_refs, &access);
            row["verification_job_refs"] = json!(refs);
            row["verification_job_refs_truncated"] = json!(truncated);
        }
    }

    /// Shared strongly-typed proof delivery execution used by both HTTP
    /// (`POST /api/verification-jobs`) and MCP (`submit_proof` / `verify_draft`).
    pub(super) async fn deliver_proof(
        &self,
        session: &McpSession,
        cmd: ProofDeliveryCommand,
        clock: DispatchClock,
    ) -> Result<Value, NativeToolError> {
        if cmd.modules.is_none() {
            match cmd.verifier_channel {
                pm_domain::VerifierChannel::Default => {
                    check_scoped_fragment(&cmd.proof_body, "proof_body", false)?;
                    check_scoped_fragment(&cmd.helpers, "helpers", true)?;
                }
                pm_domain::VerifierChannel::Pmev => {
                    skeleton::check_pmev_single_file_fragment(
                        &cmd.proof_body,
                        "proof_body",
                        false,
                    )?;
                    skeleton::check_pmev_single_file_fragment(&cmd.helpers, "helpers", true)?;
                }
            }
        }
        let validated_imports = match cmd.imports {
            Some(ref list) => Some(validate_module_names(list)?),
            None => None,
        };
        let agent_id = resolve_delivery_agent_id(session, cmd.agent_id.as_deref())?;
        let member_id = session
            .auth
            .member_id
            .clone()
            .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
        let refutation = cmd.operation == ProofDeliveryOperation::VerifyRefutation;
        validate_paired_submission(cmd.lease_epoch, cmd.submission_id.as_deref(), refutation)?;
        let explicit_submission = cmd.lease_epoch.is_some();

        if cmd.operation != ProofDeliveryOperation::SubmitProof
            && (cmd.input_tokens.is_some()
                || cmd.output_tokens.is_some()
                || cmd.tokens_used.is_some())
        {
            return Err(DomainError::BadRequest("token counts require submit_proof".into()).into());
        }

        let tokens_triple = if cmd.operation == ProofDeliveryOperation::SubmitProof {
            let (inp, outp, tot) =
                validate_token_usage(cmd.tokens_used, cmd.input_tokens, cmd.output_tokens)?;
            Some([inp, outp, tot])
        } else {
            None
        };

        let (payload, request_digest) = if let Some(ref raw_modules) = cmd.modules {
            let mod_digests: Vec<Value> = raw_modules
                .iter()
                .map(|m| {
                    let meta_bytes = serde_json::to_vec(&(&m.imports, &m.deps, &m.signatures))
                        .unwrap_or_default();
                    json!({
                        "module_name": m.module_name,
                        "path": m.path,
                        "role": m.role,
                        "code_sha256": hex::encode(Sha256::digest(m.code.as_bytes())),
                        "code_bytes": m.code.len(),
                        "meta_sha256": hex::encode(Sha256::digest(&meta_bytes)),
                        "is_root": m.is_root,
                    })
                })
                .collect();
            let mut compact = json!({
                "verifier_channel": "pmev",
                "is_multifile": true,
                "proof_body_sha256": hex::encode(Sha256::digest(cmd.proof_body.as_bytes())),
                "helpers_sha256": hex::encode(Sha256::digest(cmd.helpers.as_bytes())),
                "modules_digest": mod_digests,
            });
            if let Some(ref imports) = validated_imports {
                compact["imports"] = json!(imports);
            }
            if let Some(toks) = tokens_triple {
                compact["tokens"] = json!(toks);
            }
            let digest = submission_payload_digest(&compact);
            (compact, digest)
        } else if cmd.verifier_channel == pm_domain::VerifierChannel::Pmev {
            let raw_len = cmd.proof_body.len().saturating_add(cmd.helpers.len());
            let mut payload = if raw_len > 65_536 {
                json!({
                    "verifier_channel": "pmev",
                    "proof_body_in_zst": true,
                    "proof_body_sha256": hex::encode(Sha256::digest(cmd.proof_body.as_bytes())),
                    "proof_body_bytes": cmd.proof_body.len(),
                    "helpers_sha256": hex::encode(Sha256::digest(cmd.helpers.as_bytes())),
                    "helpers_bytes": cmd.helpers.len(),
                })
            } else {
                json!({
                    "verifier_channel": "pmev",
                    "proof_body": cmd.proof_body,
                    "helpers": cmd.helpers,
                })
            };
            if let Some(ref imports) = validated_imports {
                payload["imports"] = json!(imports);
            }
            if cmd.auto_narrow_init {
                payload["auto_narrow_init"] = json!(true);
            }
            if let Some(toks) = tokens_triple {
                payload["tokens"] = json!(toks);
            }
            let digest = submission_payload_digest(&payload);
            (payload, digest)
        } else {
            let mut payload = json!({
                "proof_body": cmd.proof_body,
                "helpers": cmd.helpers,
            });
            if let Some(ref imports) = validated_imports {
                payload["imports"] = json!(imports);
            }
            if cmd.auto_narrow_init {
                payload["auto_narrow_init"] = json!(true);
            }
            if let Some(toks) = tokens_triple {
                payload["tokens"] = json!(toks);
            }
            let digest = submission_payload_digest(&payload);
            (payload, digest)
        };

        let (job, import_hint) = if let Some(verifier) = &self.config.external_verifier {
            verifier
                .dispatch_mcp_proof_with_hints(
                    crate::verifier::McpProofDispatchInput {
                        operation: cmd.operation.as_str().to_string(),
                        node_id: cmd.node_id,
                        proof_body: cmd.proof_body,
                        helpers: cmd.helpers,
                        imports: validated_imports,
                        verifier_channel: cmd.verifier_channel,
                        modules: cmd.modules,
                        agent_id,
                        member_id,
                        authenticated_member: session.auth.member_id.clone(),
                        instance_session: session.instance_session.clone(),
                        primary_role: session.auth.primary_role.clone(),
                        lease_epoch: cmd.lease_epoch,
                        submission_id: cmd.submission_id,
                        explicit_submission,
                        request_digest,
                        payload_json: payload.to_string(),
                        lease_ttl_seconds: self.config.default_lease_ttl_seconds,
                        now: clock.now(),
                    },
                    cmd.auto_narrow_init,
                )
                .await?
        } else if refutation {
            return Err(DomainError::ServiceUnavailable(
                "refutation requires the trusted external Lean verifier".into(),
            )
            .into());
        } else {
            let job = self
                .repo
                .enqueue_verification_job(&EnqueueVerificationJobRequest {
                    operation: cmd.operation.as_str().to_string(),
                    node_id: cmd.node_id,
                    agent_id,
                    member_id,
                    authenticated_member: session.auth.member_id.clone(),
                    instance_session: session.instance_session.clone(),
                    caller_role: session.auth.primary_role.clone(),
                    lease_epoch: cmd.lease_epoch,
                    submission_id: cmd.submission_id,
                    explicit_submission,
                    request_digest,
                    request_json: payload.to_string(),
                    lease_ttl_seconds: self.config.default_lease_ttl_seconds,
                    now: clock.now(),
                })
                .await
                .map_err(DataError::into_domain)?;
            (job, None)
        };
        authorize_verification_job(session, &job)?;
        let mut reply = verification_job_payload(&job, clock.now());
        if let Some(hint) = import_hint {
            reply["import_hint"] = hint;
        }
        let payload = self.with_proof_quota(session, reply).await?;
        Ok(self
            .with_verification_job_reward(session, &job, payload, clock.now(), None)
            .await)
    }
}

const SUBMISSION_STATUS_OPERATIONS: &[&str] = &[
    "submit_refinement",
    "submit_skeleton",
    "submit_proof",
    "verify_draft",
    "verify_refutation",
];

fn child_node_ids_from_list(value: &Value) -> Vec<String> {
    value
        .get("children")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("node_id").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Presentation only. The verifier's probe budget and transport failures share
/// a settlement class. Neither that class nor elapsed time identifies the cause.
fn project_probe_timeout(
    operation: &str,
    status: &str,
    pending: bool,
    result: &mut serde_json::Map<String, Value>,
) {
    let field = |name: &str| result.get(name).unwrap_or(&Value::Null);
    let exact_budget_marker = |value: &Value| {
        value.as_str().is_some_and(|text| {
            // At the diagnostic cap a non-whitespace suffix may have been lost.
            text.chars().count() < 4096 && text.trim() == "probe exceeded its time budget"
        })
    };
    if pending
        || status != "DONE"
        || !matches!(operation, "submit_proof" | "verify_draft")
        || field("ok") != false
        || field("verified") != false
        || field("outcome") != "infra_fault"
        || field("failure_class") != "timeout"
        || field("compiler_checked") != false
        || field("execution_class") != "TRANSPORT"
        || !exact_budget_marker(field("diagnostic"))
        || result
            .get("diagnostic_truncated")
            .is_some_and(|v| v != false)
        || result.get("verifiable_fact").is_some_and(|v| v != "")
        || result
            .get("warning_count")
            .is_some_and(|v| v.as_u64() != Some(0))
    {
        return;
    }
    // Older rows echoed the diagnostic as one error. Newer rows may keep
    // non-compiler diagnostics out of the error list.
    if let Some(errors) = result.get("errors") {
        match errors.as_array().map(Vec::as_slice) {
            Some([]) => {}
            Some([only]) if exact_budget_marker(only) => {}
            _ => return,
        }
    }
    result.insert("legacy_error_code".into(), json!("TRANSPORT_TIMEOUT"));
    result.insert("error_code".into(), json!("VERIFIER_EXECUTION_TIMEOUT"));
    result.insert(
        "error".into(),
        json!("Lean 验证执行超时，尚未判定证明是否正确。"),
    );
}

/// Pure evidence mapping for the read-only submission-key lookup (`#870`).
///
/// - A committed `submission_receipts` row is transactional proof that this exact
///   six-field key mutated the graph and is never overwritten, so it takes
///   priority over any job row state. `child_node_ids` comes only from the new
///   `children` entries (never `shared_child_ids`), and `result` is always the
///   parsed receipt JSON itself (never the job's possibly stale `result_json`),
///   so receipt-only and receipt+job successes have the same result shape.
/// - Otherwise a settled (`!pending`) job is `succeeded` iff `result_json.ok` is
///   true, and `failed` otherwise (including infrastructure/env fault verdicts,
///   which are terminal for this explicit `submission_id`), returning `job_result`.
/// - In-flight (`pending`) jobs are `queued` while `verifier_request_id` is still
///   the local `pending-` reservation placeholder (only means Host has not
///   recorded an external request ID yet — not proof external work has not run),
///   and `running` once the external request ID is attached (worker queue vs.
///   compile sub-states are not persisted by the Host).
pub(super) fn project_submission_status(
    operation: &str,
    job: Option<&SubmissionExternalJobSnapshot>,
    receipt_result_json: Option<&str>,
) -> (&'static str, Option<Vec<String>>, Value) {
    let is_decomp = matches!(operation, "submit_refinement" | "submit_skeleton");
    let job_result = job
        .and_then(|j| j.result_json.as_deref())
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let receipt_value = receipt_result_json.and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let job_ok = job_result
        .as_ref()
        .and_then(|v| v.get("ok"))
        .and_then(Value::as_bool)
        == Some(true);

    if receipt_result_json.is_some() {
        let ids = if is_decomp {
            receipt_value
                .as_ref()
                .map(child_node_ids_from_list)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let result = receipt_value.unwrap_or(Value::Null);
        return ("succeeded", Some(ids), result);
    }

    match job {
        None => ("not_found", None, Value::Null),
        Some(job) if !job.pending => {
            if job_ok {
                let ids = if is_decomp {
                    job_result
                        .as_ref()
                        .and_then(|v| v.get("decomposition"))
                        .map(child_node_ids_from_list)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                ("succeeded", Some(ids), job_result.unwrap_or(Value::Null))
            } else {
                let mut result = job_result.unwrap_or(Value::Null);
                if let Some(map) = result.as_object_mut() {
                    project_probe_timeout(&job.operation, &job.status, job.pending, map);
                }
                ("failed", None, result)
            }
        }
        Some(job) if job.verifier_request_id.starts_with("pending-") => {
            ("queued", None, Value::Null)
        }
        Some(_) => ("running", None, Value::Null),
    }
}

impl<R: NodeWriteRepository + McpProverRepository> McpService<R> {
    /// Strictly read-only submission-key status lookup (`#870`), entered only
    /// from `get_verification_job` when `submission_id` is supplied. Never calls
    /// `poll_mcp_job`, external verifier HTTP, or any write repository method.
    pub(super) async fn read_submission_status(
        &self,
        session: &McpSession,
        args: &Value,
    ) -> Result<Value, NativeToolError> {
        if optional_bool(args, "include_refutation_source")?.unwrap_or(false) {
            return Err(DomainError::BadRequest(
                "include_refutation_source requires a job_id lookup".into(),
            )
            .into());
        }
        if args.get("job_id").is_some_and(|v| !v.is_null()) {
            return Err(DomainError::BadRequest(
                "provide either job_id or submission_id lookup, not both".into(),
            )
            .into());
        }
        let operation = required_str(args, "operation")?;
        if !SUBMISSION_STATUS_OPERATIONS.contains(&operation) {
            return Err(DomainError::BadRequest(
                "operation must be one of: submit_refinement, submit_skeleton, submit_proof, verify_draft, verify_refutation"
                    .into(),
            )
            .into());
        }
        let node_id = required_str(args, "node_id")?;
        let lease_epoch = optional_i32(args, "lease_epoch")?
            .filter(|epoch| *epoch >= 1)
            .ok_or_else(|| {
                DomainError::BadRequest(
                    "lease_epoch must be the positive integer returned by claim".into(),
                )
            })?;
        let submission_id = optional_present_str(args, "submission_id")?
            .ok_or_else(|| DomainError::BadRequest("submission_id is required".into()))?;
        validate_submission_id_str(submission_id)?;
        let agent_id = resolve_agent_id(session, args)?;
        let member_key = session
            .auth
            .member_id
            .clone()
            .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
        let key = SubmissionReceiptKey {
            operation: operation.to_string(),
            member_id: member_key.clone(),
            agent_id: agent_id.clone(),
            node_id: node_id.to_string(),
            lease_epoch,
            submission_id: submission_id.to_string(),
        };
        let snapshot = self
            .repo
            .lookup_submission_status(&key)
            .await
            .map_err(DataError::into_domain)?;

        if let Some(ref job) = snapshot.job {
            if !job_readable(
                session,
                job.authenticated_member.as_deref(),
                job.instance_session.as_deref(),
            ) {
                return Err(NativeToolError::Rpc(
                    -32003,
                    VERIFICATION_JOB_PRIVATE_DENIAL.to_string(),
                ));
            }
        } else if snapshot.receipt_result_json.is_some()
            && session.auth.member_id.as_deref() != Some(member_key.as_str())
            && session.auth.primary_role.as_deref() != Some("admin")
        {
            return Err(NativeToolError::Rpc(
                -32003,
                VERIFICATION_JOB_PRIVATE_DENIAL.to_string(),
            ));
        }

        let (status, child_node_ids, result) = project_submission_status(
            operation,
            snapshot.job.as_ref(),
            snapshot.receipt_result_json.as_deref(),
        );
        let job_id = snapshot.job.as_ref().map(|job| job.job_id.as_str());
        let payload = json!({
            "status": status,
            "pending": matches!(status, "queued" | "running"),
            "operation": operation,
            "node_id": node_id,
            "agent_id": agent_id,
            "lease_epoch": lease_epoch,
            "submission_id": submission_id,
            "job_id": job_id,
            "child_node_ids": child_node_ids,
            "result": result,
        });
        let payload = self.with_proof_quota(session, payload).await?;
        if let Some(job) = snapshot
            .job
            .as_ref()
            .filter(|_| operation == "submit_proof")
        {
            return Ok(self
                .with_proof_reward(
                    session,
                    (
                        &job.node_id,
                        job.node_version,
                        job.authenticated_member.as_deref(),
                    ),
                    matches!(status, "queued" | "running"),
                    status == "succeeded",
                    payload,
                )
                .await);
        }
        Ok(payload)
    }
}

#[cfg(test)]
mod tests;
