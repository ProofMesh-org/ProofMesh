use super::*;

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

pub(super) fn verification_job_payload(job: &PublicVerificationJobRecord) -> Value {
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
                let code = match map.get("execution_class").and_then(Value::as_str) {
                    Some("ENV_FAULT") => "WORKER_ENV_FAULT",
                    Some("RESOURCE_LIMIT") => "RESOURCE_LIMIT",
                    Some("TRANSPORT") => "TRANSPORT_TIMEOUT",
                    _ => "COMPILE_ERROR",
                };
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
            map.insert("peak_rss_mb".into(), peak_rss);
            map.insert("resource_limits".into(), resource_limits);
        }
    }
    json!({
        "job_id": job.job_id,
        "status": job.status,
        "pending": job.pending,
        "operation": job.operation,
        "node_id": job.node_id,
        "node_version": job.node_version,
        "lease_epoch": job.lease_epoch,
        "submission_id": job.submission_id,
        "result": parsed_result,
    })
}

impl<R: NodeWriteRepository + McpProverRepository> McpService<R> {
    /// Enqueue a verification job through the HTTP REST endpoint
    /// (`POST /api/verification-jobs`), sharing exact validation and authorization
    /// with the MCP `verify_draft` / `submit_proof` tools.
    pub async fn enqueue_verification_job_http(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, DomainError> {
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
        ];
        if obj.keys().any(|k| !ALLOWED_KEYS.contains(&k.as_str())) {
            return Err(DomainError::BadRequest(
                "invalid verification job arguments".into(),
            ));
        }
        let operation = obj
            .get("operation")
            .and_then(Value::as_str)
            .filter(|op| matches!(*op, "verify_draft" | "submit_proof"))
            .ok_or_else(|| {
                DomainError::BadRequest("operation must be verify_draft or submit_proof".into())
            })?;
        self.execute_verification_enqueue(session, operation, args, now)
            .await
            .map_err(native_error_to_domain)
    }

    /// Fetch a verification job through the HTTP REST endpoint
    /// (`GET /api/verification-jobs/{job_id}`).
    pub async fn get_verification_job_http(
        &self,
        session: &McpSession,
        job_id: &str,
        now: f64,
    ) -> Result<Value, DomainError> {
        if session.is_verifier_role() {
            return Err(DomainError::Forbidden(
                "verifier role restricted to worker endpoints".into(),
            ));
        }
        let job = self
            .repo
            .get_verification_job(job_id, now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound("verification job not found".into()))?;
        authorize_verification_job(session, &job)
            .map_err(|(_, msg)| DomainError::Forbidden(msg))?;
        Ok(verification_job_payload(&job))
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

    pub(super) async fn execute_verification_enqueue(
        &self,
        session: &McpSession,
        operation: &str,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        let node_id = required_str(args, "node_id")?;
        let proof_body = required_str(args, "proof_body")?;
        let helpers = optional_str(args, "helpers").unwrap_or("");
        check_scoped_fragment(proof_body, "proof_body", false)?;
        check_scoped_fragment(helpers, "helpers", true)?;
        let imports_supplied = args.get("imports").is_some_and(|v| !v.is_null());
        let imports = validate_module_names(&optional_str_list(args, "imports")?)?;
        let agent_id = resolve_agent_id(session, args)?;
        let member_id = session
            .auth
            .member_id
            .clone()
            .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
        let lease_epoch = optional_i32(args, "lease_epoch")?;
        let submission_id = optional_str(args, "submission_id").map(str::to_string);
        validate_paired_submission(lease_epoch, submission_id.as_deref(), false)?;
        let explicit_submission = lease_epoch.is_some();

        let input_tokens = optional_i64(args, "input_tokens")?;
        let output_tokens = optional_i64(args, "output_tokens")?;
        let tokens_used = optional_i64(args, "tokens_used")?;
        if operation == "verify_draft"
            && (input_tokens.is_some() || output_tokens.is_some() || tokens_used.is_some())
        {
            return Err(DomainError::BadRequest("token counts require submit_proof".into()).into());
        }

        let mut payload = json!({
            "proof_body": proof_body,
            "helpers": helpers,
        });
        if imports_supplied {
            payload["imports"] = json!(imports);
        }
        if operation == "submit_proof" {
            let (inp, outp, tot) = validate_token_usage(tokens_used, input_tokens, output_tokens)?;
            payload["tokens"] = json!([inp, outp, tot]);
        }

        let request_digest = submission_payload_digest(&payload);
        let job = self
            .repo
            .enqueue_verification_job(&EnqueueVerificationJobRequest {
                operation: operation.to_string(),
                node_id: node_id.to_string(),
                agent_id,
                member_id,
                authenticated_member: session.auth.member_id.clone(),
                instance_session: session.instance_session.clone(),
                caller_role: session.auth.primary_role.clone(),
                lease_epoch,
                submission_id,
                explicit_submission,
                request_digest,
                request_json: payload.to_string(),
                lease_ttl_seconds: self.config.default_lease_ttl_seconds,
                now,
            })
            .await
            .map_err(DataError::into_domain)?;
        authorize_verification_job(session, &job)?;
        Ok(verification_job_payload(&job))
    }
}
