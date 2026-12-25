use super::super::*;

impl<R: NodeWriteRepository + McpProverRepository> McpService<R> {
    pub(super) async fn handle_save_checkpoint(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        let node_id = required_str(args, "node_id")?;
        let agent_id = resolve_agent_id(session, args)?;
        let member_key = session
            .auth
            .member_id
            .clone()
            .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
        let parsed = bounds::parse_checkpoint(args, &agent_id, &self.config.model_tiers)?;
        let release = optional_bool(args, "release")?.unwrap_or(false);
        let lease_epoch = optional_i32(args, "lease_epoch")?;
        let expected_version = optional_i32(args, "version")?;
        let submission_id = optional_present_str(args, "submission_id")?.map(str::to_string);
        validate_paired_submission(lease_epoch, submission_id.as_deref(), false)?;
        let (input_tokens, output_tokens, total_tokens) = validate_token_usage(
            optional_i64(args, "tokens_used")?,
            optional_i64(args, "input_tokens")?,
            optional_i64(args, "output_tokens")?,
        )?;
        let request_digest = submission_id
            .as_ref()
            .map(|_| canonical_digest("save_checkpoint", args));
        let is_planner = session.auth.planner() && !session.is_instance();
        let lease_ttl_seconds = if is_planner {
            PLANNER_DEFAULT_LEASE_TTL_SECONDS
        } else {
            self.config.default_lease_ttl_seconds
        };
        let outcome = self
            .repo
            .save_checkpoint(&SaveCheckpointRequest {
                node_id: node_id.to_string(),
                agent_id,
                member_key,
                lease_epoch,
                expected_version,
                checkpoint_code: parsed.checkpoint_code,
                release,
                input_tokens,
                output_tokens,
                total_tokens,
                lease_ttl_seconds: Some(lease_ttl_seconds),
                submission_id,
                request_digest,
                now,
            })
            .await
            .map_err(DataError::into_domain)?;
        let mut reply = json!(outcome);
        match parsed.warning {
            Some(bounds::CheckpointWarning::Empty) => {
                reply["checkpoint_warning"] = json!(EMPTY_CHECKPOINT_WARNING);
            }
            Some(bounds::CheckpointWarning::NoteOnly) => {
                reply["checkpoint_warning"] = json!(NOTE_ONLY_CHECKPOINT_WARNING);
            }
            None => {}
        }
        Ok(reply)
    }

    pub(super) async fn handle_report_failure(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        let node_id = required_str(args, "node_id")?;
        let agent_id = resolve_agent_id(session, args)?;
        let member_key = session
            .auth
            .member_id
            .clone()
            .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
        let failure_class = required_str(args, "failure_class")?;
        if !FAILURE_CLASSES.contains(&failure_class) {
            return Err(DomainError::BadRequest("invalid failure_class".into()).into());
        }
        let lease_epoch = optional_i32(args, "lease_epoch")?;
        let expected_version = optional_i32(args, "version")?;
        let release = args.get("release").and_then(Value::as_bool).unwrap_or(true);
        let submission_id = optional_str(args, "submission_id").map(str::to_string);
        if let Some(ep) = lease_epoch {
            if ep < 1 {
                return Err(DomainError::BadRequest(
                    "lease_epoch must be the positive integer returned by claim".into(),
                )
                .into());
            }
        }
        if let Some(ref sid) = submission_id {
            validate_paired_submission(lease_epoch, Some(sid.as_str()), true)?;
        }
        let (input_tokens, output_tokens, total_tokens) = validate_token_usage(
            optional_i64(args, "tokens_used")?,
            optional_i64(args, "input_tokens")?,
            optional_i64(args, "output_tokens")?,
        )?;
        let request_digest = submission_id
            .as_ref()
            .map(|_| canonical_digest("report_failure", args));
        let ev = bounds::parse_failure_evidence(args)?;
        let outcome = self
            .repo
            .report_failure(&ReportFailureRequest {
                node_id: node_id.to_string(),
                agent_id,
                member_key,
                model_family: ev.model_family,
                lease_epoch,
                expected_version,
                failure_class: failure_class.to_string(),
                strategy_fingerprint: ev.strategy_fingerprint,
                tried_approach: ev.tried_approach,
                lean_error_digest: ev.lean_error_digest,
                verifiable_fact: ev.verifiable_fact,
                recommended_action: ev.recommended_action,
                compiler_fact: sanitize_compiler_observation(args, "compiler_fact")?,
                compiler_digest: sanitize_compiler_observation(args, "compiler_digest")?,
                input_tokens,
                output_tokens,
                total_tokens,
                release,
                submission_id,
                request_digest,
                now,
            })
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!(outcome))
    }

    pub(super) async fn handle_post_note(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        let (task_id, node_id, content) = bounds::post_note_fields(args)?;
        let kind = optional_str(args, "kind").unwrap_or("proof_idea");
        if !NOTE_KINDS.contains(&kind) {
            return Err(DomainError::BadRequest("invalid note kind".into()).into());
        }
        if kind == "planner_broadcast" && !session.auth.planner() {
            return Err(NativeToolError::Rpc(
                -32003,
                "planner role required for planner_broadcast".into(),
            ));
        }
        let author_member = session
            .auth
            .member_id
            .clone()
            .unwrap_or_else(|| "host".into());
        let author_role = session
            .auth
            .primary_role
            .clone()
            .unwrap_or_else(|| "prover".into());
        let authority = if session.auth.planner() {
            "planner"
        } else {
            "member"
        };
        let note = self
            .repo
            .post_note(&PostNoteRequest {
                task_id,
                node_id,
                author_member,
                author_role,
                kind: kind.to_string(),
                authority: authority.to_string(),
                content,
                now,
            })
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!(note))
    }

    pub(super) async fn handle_list_notes(&self, args: &Value) -> Result<Value, NativeToolError> {
        let task_id = required_str(args, "task_id")?;
        let after_note_id = optional_i64(args, "after_note_id")?.unwrap_or(0).max(0);
        let limit = optional_i64(args, "limit")?.unwrap_or(50).clamp(1, 200);
        let kind = optional_str(args, "kind");
        if kind.is_some_and(|k| !NOTE_KINDS.contains(&k)) {
            return Err(DomainError::BadRequest("invalid note kind".into()).into());
        }
        let notes = self
            .repo
            .list_notes(&ListNotesQuery {
                task_id: task_id.to_string(),
                node_id: optional_str(args, "node_id").map(str::to_string),
                kind: kind.map(str::to_string),
                after_note_id,
                limit,
            })
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"task_id": task_id, "notes": notes}))
    }

    pub(super) async fn handle_report_presence(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        let member_key = session.auth.member_id.clone().ok_or_else(|| {
            DomainError::BadRequest("authenticated member required for presence".into())
        })?;
        let model_id = normalize_model_id(required_str(args, "model_id")?)?;
        let harness = normalize_harness(required_str(args, "harness")?)?;
        let role = session
            .auth
            .primary_role
            .clone()
            .unwrap_or_else(|| "prover".into());
        let roles: Vec<String> = session.auth.roles.iter().cloned().collect();
        self.repo
            .report_presence(&ReportPresenceRequest {
                member_key: member_key.clone(),
                role,
                roles,
                harness: harness.clone(),
                model_id: model_id.clone(),
                last_action: "report_presence".into(),
                now,
            })
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({
            "ok": true,
            "member_id": member_key,
            "model_id": model_id,
            "harness": harness,
            "recorded_at": now,
        }))
    }
}
