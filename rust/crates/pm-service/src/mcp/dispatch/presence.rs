use super::super::*;

impl<R: NodeWriteRepository + McpProverRepository> McpService<R> {
    /// Persist PG `member_presence` liveness/display action.
    ///
    /// `metadata_args` is `Some(args)` ONLY after validated success (successful
    /// substantive work) so attribution can be recorded. Pre-execute and protocol
    /// paths pass `None`: harness/model_id are sent as the `"unknown"` sentinel
    /// and the repository preserves any stored identity, so failed calls can
    /// never overwrite harness/model_id from caller arguments.
    pub(super) async fn touch_mcp_presence(
        &self,
        session: &McpSession,
        action: &str,
        metadata_args: Option<&Value>,
        now: f64,
    ) {
        let Some(member_key) = session.auth.member_id.clone() else {
            return;
        };
        let role = if session.is_instance() {
            "prover".to_string()
        } else {
            session
                .auth
                .primary_role
                .clone()
                .unwrap_or_else(|| "prover".into())
        };
        let roles: Vec<String> = if session.auth.roles.is_empty() {
            vec![role.clone()]
        } else {
            session.auth.roles.iter().cloned().collect()
        };
        let harness: String = metadata_args
            .and_then(|a| a.get("harness"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .chars()
            .take(64)
            .collect();
        let model_id: String = metadata_args
            .and_then(|a| a.get("model_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .chars()
            .take(128)
            .collect();
        let _ = self
            .repo
            .report_presence(&ReportPresenceRequest {
                member_key,
                role,
                roles,
                harness,
                model_id,
                last_action: action.to_string(),
                now,
            })
            .await;
    }

    /// Record authenticated MCP liveness/work in the shared in-memory TTL map (#1093).
    /// Pure memory: this helper never calls the repository, never writes
    /// `member_presence`, and never touches leases.
    ///
    /// - `target: None` (protocol `initialize`/`ping`/`tools/list`, or pre-execute
    ///   after RBAC + `orthogonal::resolve` pass): refreshes only general
    ///   `last_seen_at` / action (plus `last_prover_seen_at` when
    ///   `is_prover = true`), never `last_work_at` (`substantive_work = false`)
    ///   and NEVER harness/model_id from request params/arguments.
    /// - `target: Some(resolved_target)`: called ONLY after `execute_native_tool`
    ///   returned `Ok(payload)` and `is_successful_work_payload` accepted it; the
    ///   tracker additionally requires `is_prover = true` before refreshing
    ///   `last_work_at`, so planner/admin work never marks Prover `S_W`.
    pub(super) fn note_mcp_activity(
        &self,
        session: &McpSession,
        action: &str,
        target: Option<&str>,
        now: f64,
    ) {
        let substantive_work = target.is_some_and(crate::presence::is_substantive_work_target);
        let Some(member_key) = session.auth.member_id.as_deref().filter(|m| !m.is_empty()) else {
            return;
        };
        let role = if session.is_instance() {
            "prover"
        } else {
            session.auth.primary_role.as_deref().unwrap_or("prover")
        };
        let is_prover = if session.auth.roles.is_empty() {
            role == "prover"
        } else {
            session.auth.roles.contains("prover")
        };
        self.config.presence.record(
            member_key,
            &crate::presence::PresenceActivity {
                action,
                is_prover,
                substantive_work,
                harness: None,
                model_id: None,
            },
            now,
        );
    }

    /// Metadata-only identity update (harness/model_id) for an existing tracker
    /// entry. Never refreshes liveness/action/work and never creates entries.
    /// Called ONLY after validated success:
    /// - `report_presence` after required_str + normalize_* + repo write succeeded
    ///   (`payload.ok == true`), using the normalized values from the payload;
    /// - successful substantive work (`is_successful_work_payload`), using the
    ///   self-reported attribution arguments.
    pub(super) fn note_mcp_metadata(
        &self,
        session: &McpSession,
        harness: Option<&str>,
        model_id: Option<&str>,
        now: f64,
    ) {
        let Some(member_key) = session.auth.member_id.as_deref().filter(|m| !m.is_empty()) else {
            return;
        };
        self.config
            .presence
            .record_metadata(member_key, harness, model_id, now);
    }

    /// Extract self-reported attribution from tool arguments for a post-success
    /// metadata-only update. Must not be called on pre-execute/failed paths.
    pub(super) fn note_mcp_metadata_from_args(&self, session: &McpSession, args: &Value, now: f64) {
        self.note_mcp_metadata(
            session,
            args.get("harness").and_then(Value::as_str),
            args.get("model_id").and_then(Value::as_str),
            now,
        );
    }

    /// Post-execution work/liveness update and the single PG touch for substantive
    /// candidates; failed/`ok:false`/empty-claim candidates touch with `unknown`.
    /// Only validated `ok:true` report_presence or successful work updates identity.
    pub(super) async fn note_mcp_tool_success(
        &self,
        session: &McpSession,
        action: &str,
        target: &str,
        args: &Value,
        executed: &Result<Value, NativeToolError>,
        now: f64,
    ) {
        let substantive_candidate = crate::presence::is_substantive_work_target(target);
        let Ok(payload) = executed else {
            if substantive_candidate {
                self.touch_mcp_presence(session, action, None, now).await;
            }
            return;
        };
        if crate::presence::is_successful_work_payload(target, Some(payload)) {
            // Successful substantive work: tracker + PG carry attribution args.
            self.note_mcp_activity(session, action, Some(target), now);
            self.note_mcp_metadata_from_args(session, args, now);
            self.touch_mcp_presence(session, action, Some(args), now)
                .await;
        } else if target == "report_presence"
            && payload.get("ok").and_then(Value::as_bool) == Some(true)
        {
            // Identity committed only after validation + repo.report_presence success.
            self.note_mcp_metadata(
                session,
                payload.get("harness").and_then(Value::as_str),
                payload.get("model_id").and_then(Value::as_str),
                now,
            );
        } else if substantive_candidate {
            // `ok:false` / `claimed:false`: liveness/action only; no attribution args.
            self.touch_mcp_presence(session, action, None, now).await;
        }
    }
}

#[cfg(test)]
mod tests;
