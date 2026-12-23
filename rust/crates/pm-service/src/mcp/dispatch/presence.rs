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
mod tests {
    use crate::auth::AuthContext;
    use crate::mcp::{McpConfig, McpOutcome, McpService, McpSession};
    use crate::presence::{PresenceSnapshot, PresenceTracker};
    use crate::verifier::{
        ExternalVerifierRuntime, McpDecompositionDispatchInput, McpDecompositionOutcome,
        McpProofDispatchInput, ReplanGlueCheckInput, ReplanGlueCheckOutcome,
    };
    use pm_data::{DataError, McpProverRepository, McpReadRepository, NodeWriteRepository};
    use pm_domain::*;
    use serde_json::{json, Value};
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    fn unused<T>() -> Result<T, DataError> {
        Err(DataError::Unavailable(
            "unused in dispatch presence test".into(),
        ))
    }

    #[derive(Clone)]
    struct RecRepo {
        presence_writes: Arc<AtomicUsize>,
        renew_ok: Arc<Mutex<bool>>,
        claim_next_lease: Arc<Mutex<Option<ClaimedNodeLease>>>,
        claim_node_lease: Arc<Mutex<Option<ClaimedNodeLease>>>,
    }

    impl RecRepo {
        fn new() -> Self {
            Self {
                presence_writes: Arc::new(AtomicUsize::new(0)),
                renew_ok: Arc::new(Mutex::new(false)),
                claim_next_lease: Arc::new(Mutex::new(None)),
                claim_node_lease: Arc::new(Mutex::new(None)),
            }
        }
    }

    #[async_trait::async_trait]
    impl McpReadRepository for RecRepo {
        async fn list_failure_history(
            &self,
            _: &ListFailureHistoryQuery,
            _: f64,
        ) -> Result<FailureHistoryPage, DataError> {
            unused()
        }
        async fn get_task_scope(&self, _: &str) -> Result<Option<TaskScopeRecord>, DataError> {
            unused()
        }
        async fn get_task_overview_bundle(
            &self,
            _: &str,
            _: f64,
        ) -> Result<Option<TaskOverviewBundle>, DataError> {
            unused()
        }
        async fn search_verified_lemmas(
            &self,
            _: &SearchVerifiedLemmasQuery,
        ) -> Result<Vec<VerifiedLemmaRecord>, DataError> {
            Ok(Vec::new())
        }
        async fn lookup_submission_status(
            &self,
            _: &SubmissionReceiptKey,
        ) -> Result<SubmissionStatusSnapshot, DataError> {
            unused()
        }
    }

    #[async_trait::async_trait]
    impl NodeWriteRepository for RecRepo {
        async fn claim_node(&self, req: &ClaimNodeRequest) -> Result<ClaimedNodeLease, DataError> {
            match self.claim_node_lease.lock().unwrap().clone() {
                Some(lease) => Ok(lease),
                None => Err(DataError::NotFound(format!("node {}", req.node_id))),
            }
        }
        async fn claim_next_node(
            &self,
            _: &ClaimNextNodeRequest,
        ) -> Result<Option<ClaimedNodeLease>, DataError> {
            Ok(self.claim_next_lease.lock().unwrap().clone())
        }
        async fn renew_lease(
            &self,
            req: &RenewLeaseRequest,
        ) -> Result<LeaseStatusRecord, DataError> {
            if *self.renew_ok.lock().unwrap() {
                Ok(LeaseStatusRecord {
                    node_id: req.node_id.clone(),
                    status: "LEASED".into(),
                    lease_expires_at: Some(req.now + req.lease_ttl_seconds),
                    remaining_seconds: req.lease_ttl_seconds,
                    ..Default::default()
                })
            } else {
                Err(DataError::NotFound(format!("node {}", req.node_id)))
            }
        }
        async fn get_lease_status(
            &self,
            _: &str,
            _: Option<&str>,
            _: f64,
        ) -> Result<Option<LeaseStatusRecord>, DataError> {
            unused()
        }
        async fn list_open_nodes(&self, _: &str, _: f64) -> Result<Vec<OpenNodeItem>, DataError> {
            unused()
        }
        async fn list_active_leases(
            &self,
            _: &str,
            _: f64,
        ) -> Result<Vec<MemberLeaseItem>, DataError> {
            unused()
        }
        async fn save_checkpoint(
            &self,
            _: &SaveCheckpointRequest,
        ) -> Result<SaveCheckpointOutcome, DataError> {
            unused()
        }
        async fn report_failure(
            &self,
            req: &ReportFailureRequest,
        ) -> Result<ReportFailureOutcome, DataError> {
            Ok(ReportFailureOutcome {
                failure_id: 1,
                node_id: req.node_id.clone(),
                status: "FAILED_FALSE".into(),
                released: req.release,
                ..Default::default()
            })
        }
        async fn record_or_replay_submission_receipt(
            &self,
            _: &SubmissionReceiptKey,
            _: &str,
            _: &str,
        ) -> Result<SubmissionReceiptOutcome, DataError> {
            unused()
        }
        async fn post_note(&self, _: &PostNoteRequest) -> Result<TaskNoteRecord, DataError> {
            unused()
        }
        async fn list_notes(&self, _: &ListNotesQuery) -> Result<Vec<TaskNoteRecord>, DataError> {
            unused()
        }
        async fn report_presence(&self, _: &ReportPresenceRequest) -> Result<(), DataError> {
            self.presence_writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn lock_nodes_ascending(
            &self,
            _: &[String],
        ) -> Result<Vec<LockedNodeSnapshot>, DataError> {
            unused()
        }
        async fn enqueue_verification_job(
            &self,
            _: &EnqueueVerificationJobRequest,
        ) -> Result<PublicVerificationJobRecord, DataError> {
            unused()
        }
        async fn verification_job_owners(
            &self,
            _: &[String],
        ) -> Result<Vec<VerificationJobOwner>, DataError> {
            unused()
        }
        async fn get_verification_job(
            &self,
            _: &str,
            _: f64,
        ) -> Result<Option<PublicVerificationJobRecord>, DataError> {
            unused()
        }
        async fn commit_verified_proof(
            &self,
            _: &CommitVerifiedProofRequest,
        ) -> Result<CommitVerifiedProofOutcome, DataError> {
            unused()
        }
        async fn commit_decomposition(
            &self,
            _: &CommitDecompositionRequest,
        ) -> Result<CommitDecompositionOutcome, DataError> {
            unused()
        }
    }

    impl McpProverRepository for RecRepo {}

    #[derive(Clone, Copy)]
    enum DecompMode {
        Commit,
        Reject,
        FailDomain,
    }

    struct StubDecompVerifier {
        mode: Arc<Mutex<DecompMode>>,
    }

    #[async_trait::async_trait]
    impl ExternalVerifierRuntime for StubDecompVerifier {
        async fn dispatch_mcp_proof(
            &self,
            _: McpProofDispatchInput,
        ) -> Result<PublicVerificationJobRecord, DomainError> {
            Err(DomainError::ServiceUnavailable("unused".into()))
        }
        async fn dispatch_mcp_decomposition(
            &self,
            _: McpDecompositionDispatchInput,
        ) -> Result<McpDecompositionOutcome, DomainError> {
            match *self.mode.lock().unwrap() {
                DecompMode::Commit => Ok(McpDecompositionOutcome::Committed(Box::new(
                    CommitDecompositionOutcome {
                        node_id: "n1".into(),
                        status: "DECOMPOSED".into(),
                        ..Default::default()
                    },
                ))),
                DecompMode::Reject => Ok(McpDecompositionOutcome::Rejected(json!({
                    "ok": false,
                    "verified": false,
                    "error": "glue verification failed",
                }))),
                DecompMode::FailDomain => Err(DomainError::Conflict("stale lease for n1".into())),
            }
        }
        async fn poll_mcp_job(
            &self,
            _: &str,
            _: f64,
        ) -> Result<Option<PublicVerificationJobRecord>, DomainError> {
            Ok(None)
        }
        async fn verify_replan_glue(
            &self,
            _: ReplanGlueCheckInput,
        ) -> Result<ReplanGlueCheckOutcome, DomainError> {
            match *self.mode.lock().unwrap() {
                DecompMode::Commit => Ok(ReplanGlueCheckOutcome::Verified),
                DecompMode::Reject => Ok(ReplanGlueCheckOutcome::Rejected(json!({
                    "ok": false,
                    "verified": false,
                    "error": "glue verification failed",
                }))),
                DecompMode::FailDomain => Err(DomainError::Conflict("glue check failed".into())),
            }
        }
    }

    struct Ctx {
        mcp: McpService<RecRepo>,
        repo: RecRepo,
        tracker: Arc<PresenceTracker>,
    }

    impl Ctx {
        fn new() -> Self {
            Self::with_config(McpConfig::default())
        }

        fn with_decomp(mode: Arc<Mutex<DecompMode>>) -> Self {
            Self::with_config(McpConfig {
                native_decomposition: true,
                external_verifier: Some(Arc::new(StubDecompVerifier { mode })),
                ..McpConfig::default()
            })
        }

        fn with_config(mut cfg: McpConfig) -> Self {
            let tracker = Arc::new(PresenceTracker::default());
            cfg.presence = tracker.clone();
            let repo = RecRepo::new();
            let mcp = McpService::new(repo.clone(), cfg);
            Self { mcp, repo, tracker }
        }

        fn session(member: &str, role: &str) -> McpSession {
            McpSession::from_auth(AuthContext {
                member_id: Some(member.to_string()),
                roles: BTreeSet::from([role.to_string()]),
                primary_role: Some(role.to_string()),
                ..Default::default()
            })
        }

        async fn rpc(&self, s: &McpSession, msg: Value, now: f64) -> McpOutcome {
            self.mcp.dispatch(s, &msg, now).await
        }

        async fn tool(&self, s: &McpSession, name: &str, args: Value, now: f64) -> Value {
            let McpOutcome::Reply(reply) = self
                .rpc(s, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}), now)
                .await
            else {
                panic!("expected reply for tool {name}");
            };
            reply
        }

        fn entry(&self, member: &str, now: f64) -> Option<PresenceSnapshot> {
            self.tracker
                .active(now)
                .into_iter()
                .find(|e| e.member_key == member)
        }

        fn assert_connected_not_working(&self, member: &str, now: f64) {
            let e = self
                .entry(member, now)
                .expect("member connected in tracker");
            assert!(e.connected, "{member} must be connected");
            assert!(e.prover_connected, "{member} must be prover_connected");
            assert!(!e.work_recent, "{member} must not be work_recent");
            assert_eq!(e.last_work_at, None, "{member} must not have last_work_at");
        }

        fn assert_working(&self, member: &str, now: f64) {
            let e = self.entry(member, now).expect("member in tracker");
            assert!(e.work_recent, "{member} must be work_recent");
            assert_eq!(e.last_work_at, Some(now), "{member} last_work_at");
        }
    }

    fn sample_lease(node_id: &str, now: f64) -> ClaimedNodeLease {
        ClaimedNodeLease {
            node_id: node_id.into(),
            task_id: "t1".into(),
            version: 1,
            lease_epoch: 1,
            status: "LEASED".into(),
            claimed_by: "Ada:1".into(),
            lease_expires_at: now + 1800.0,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn failed_renew_and_nonexistent_node_are_connected_only_success_is_working() {
        let ctx = Ctx::new();
        let ada = Ctx::session("Ada", "prover");

        // Canonical manage_lease(action="renew") -> target renew_lease, repo NotFound.
        let out = ctx
            .tool(
                &ada,
                "manage_lease",
                json!({"action":"renew","node_id":"n-missing"}),
                100.0,
            )
            .await;
        assert_eq!(out["result"]["isError"], true);
        assert_eq!(out["result"]["content"][0]["type"], "text");
        ctx.assert_connected_not_working("Ada", 100.0);
        assert_eq!(
            ctx.entry("Ada", 100.0).unwrap().last_action,
            "manage_lease",
            "pre-execute liveness & display metadata still recorded"
        );
        assert_eq!(ctx.repo.presence_writes.load(Ordering::SeqCst), 1);

        // Legacy renew_lease alias on nonexistent node -> also connected only.
        let out = ctx
            .tool(&ada, "renew_lease", json!({"node_id":"n-missing-2"}), 120.0)
            .await;
        assert_eq!(out["result"]["isError"], true);
        ctx.assert_connected_not_working("Ada", 120.0);
        assert_eq!(ctx.entry("Ada", 120.0).unwrap().last_seen_at, 120.0);

        // Now renew succeeds -> canonical and legacy both refresh last_work_at.
        *ctx.repo.renew_ok.lock().unwrap() = true;
        let ok = ctx
            .tool(
                &ada,
                "manage_lease",
                json!({"action":"renew","node_id":"n-ok"}),
                150.0,
            )
            .await;
        assert_eq!(ok["result"]["isError"], false);
        ctx.assert_working("Ada", 150.0);

        let bob = Ctx::session("Bob", "prover");
        let ok = ctx
            .tool(&bob, "renew_lease", json!({"node_id":"n-bob"}), 160.0)
            .await;
        assert_eq!(ok["result"]["isError"], false);
        ctx.assert_working("Bob", 160.0);
    }

    #[tokio::test]
    async fn claim_next_empty_poll_is_connected_and_success_is_working() {
        let ctx = Ctx::new();
        let ada = Ctx::session("Ada", "prover");
        let bob = Ctx::session("Bob", "prover");

        // Empty claim_next_node returns isError:false with claimed:false -> connected only.
        let empty = ctx.tool(&ada, "claim_next_node", json!({}), 100.0).await;
        assert_eq!(empty["result"]["isError"], false);
        ctx.assert_connected_not_working("Ada", 100.0);

        // Canonical claim_node without node_id also resolves to claim_next_node.
        let canon_empty = ctx.tool(&ada, "claim_node", json!({}), 110.0).await;
        assert_eq!(canon_empty["result"]["isError"], false);
        ctx.assert_connected_not_working("Ada", 110.0);

        // Successful next-node claim via canonical and legacy -> working.
        *ctx.repo.claim_next_lease.lock().unwrap() = Some(sample_lease("n-next", 120.0));
        let ok = ctx.tool(&ada, "claim_node", json!({}), 120.0).await;
        assert_eq!(ok["result"]["isError"], false);
        ctx.assert_working("Ada", 120.0);

        *ctx.repo.claim_next_lease.lock().unwrap() = Some(sample_lease("n-bob", 130.0));
        let ok = ctx.tool(&bob, "claim_next_node", json!({}), 130.0).await;
        assert_eq!(ok["result"]["isError"], false);
        ctx.assert_working("Bob", 130.0);

        // Targeted claim_node: nonexistent node fails -> connected; success -> working.
        let cara = Ctx::session("Cara", "prover");
        let miss = ctx
            .tool(&cara, "claim_node", json!({"node_id":"n-missing"}), 140.0)
            .await;
        assert_eq!(miss["result"]["isError"], true);
        ctx.assert_connected_not_working("Cara", 140.0);

        // force_takeover by non-planner is NativeToolError::Domain(Forbidden) -> connected.
        let force = ctx
            .tool(
                &cara,
                "claim_node",
                json!({"node_id":"n-x","force_takeover":true}),
                145.0,
            )
            .await;
        assert_eq!(force["result"]["isError"], true);
        ctx.assert_connected_not_working("Cara", 145.0);

        *ctx.repo.claim_node_lease.lock().unwrap() = Some(sample_lease("n-real", 150.0));
        let ok = ctx
            .tool(&cara, "claim_node", json!({"node_id":"n-real"}), 150.0)
            .await;
        assert_eq!(ok["result"]["isError"], false);
        ctx.assert_working("Cara", 150.0);
    }

    #[tokio::test]
    async fn decompose_canonical_success_rejection_and_errors_follow_success_rule() {
        let mode = Arc::new(Mutex::new(DecompMode::Commit));
        let ctx = Ctx::with_decomp(mode.clone());
        let refinement = |extra: Value| {
            let mut v = json!({
                "mode": "refinement",
                "node_id": "n1",
                "glue_proof": "by exact True.intro",
                "lease_epoch": 1,
                "submission_id": "sub-1",
                "child_specs": [
                    {"node_id": "c1", "statement": "True"},
                    {"node_id": "c2", "statement": "True"}
                ],
            });
            if let Some(obj) = extra.as_object() {
                for (k, val) in obj {
                    v[k] = val.clone();
                }
            }
            v
        };

        // 1. Committed -> working.
        let s1 = Ctx::session("DecOk", "prover");
        let ok = ctx
            .tool(&s1, "decompose_node", refinement(json!({})), 100.0)
            .await;
        assert_eq!(ok["result"]["isError"], false, "{ok}");
        ctx.assert_working("DecOk", 100.0);

        // 2. Rejected payload has existing "ok": false (tool isError:true) -> connected.
        *mode.lock().unwrap() = DecompMode::Reject;
        let s2 = Ctx::session("DecRej", "prover");
        let rej = ctx
            .tool(&s2, "decompose_node", refinement(json!({})), 110.0)
            .await;
        assert_eq!(rej["result"]["isError"], true);
        ctx.assert_connected_not_working("DecRej", 110.0);

        // Skeleton mode mapped to submit_skeleton: Rejected also connected.
        let rej_skel = ctx
            .tool(
                &s2,
                "decompose_node",
                json!({
                    "mode": "skeleton",
                    "node_id": "n1",
                    "skeleton_proof": "by have h : True := by sorry; exact h",
                    "lease_epoch": 1,
                    "submission_id": "sub-skel-1",
                }),
                120.0,
            )
            .await;
        assert_eq!(rej_skel["result"]["isError"], true, "{rej_skel}");
        ctx.assert_connected_not_working("DecRej", 120.0);

        // Skeleton Committed -> working (canonical -> resolved target submit_skeleton).
        *mode.lock().unwrap() = DecompMode::Commit;
        let s3 = Ctx::session("SkelOk", "prover");
        let ok_skel = ctx
            .tool(
                &s3,
                "decompose_node",
                json!({
                    "mode": "skeleton",
                    "node_id": "n1",
                    "skeleton_proof": "by have h : True := by sorry; exact h",
                    "lease_epoch": 1,
                    "submission_id": "sub-skel-2",
                }),
                125.0,
            )
            .await;
        assert_eq!(ok_skel["result"]["isError"], false, "{ok_skel}");
        ctx.assert_working("SkelOk", 125.0);

        // 3. NativeToolError::Domain from verifier -> connected.
        *mode.lock().unwrap() = DecompMode::FailDomain;
        let s4 = Ctx::session("DecErr", "prover");
        let err = ctx
            .tool(&s4, "decompose_node", refinement(json!({})), 130.0)
            .await;
        assert_eq!(err["result"]["isError"], true);
        ctx.assert_connected_not_working("DecErr", 130.0);

        // 4. NativeToolError::Rpc (-32003 min_tier by non-planner) -> connected.
        let s5 = Ctx::session("DecRpc", "prover");
        let rpc_err = ctx
            .tool(
                &s5,
                "decompose_node",
                refinement(json!({"child_specs": [
                    {"node_id":"c1","statement":"True","min_tier":"S"},
                    {"node_id":"c2","statement":"True"}
                ]})),
                140.0,
            )
            .await;
        assert_eq!(rpc_err["error"]["code"], -32003, "{rpc_err}");
        ctx.assert_connected_not_working("DecRpc", 140.0);
    }

    #[tokio::test]
    async fn report_failure_success_and_empty_search_count_as_work_but_failures_do_not() {
        let ctx = Ctx::new();
        let ada = Ctx::session("Ada", "prover");
        let rf = ctx
            .tool(
                &ada,
                "report_failure",
                json!({"node_id":"n1","failure_class":"LOCAL_STUCK"}),
                100.0,
            )
            .await;
        assert_eq!(rf["result"]["isError"], false, "{rf}");
        ctx.assert_working("Ada", 100.0);

        // Failed report_failure (invalid failure_class) does not refresh last_work_at.
        let bad_rf = ctx
            .tool(
                &ada,
                "report_failure",
                json!({"node_id":"n1","failure_class":"NOPE"}),
                200.0,
            )
            .await;
        assert_eq!(bad_rf["result"]["isError"], true);
        let e = ctx.entry("Ada", 200.0).unwrap();
        assert_eq!(
            e.last_work_at,
            Some(100.0),
            "failed report_failure must not move last_work_at"
        );

        // Empty search results still count as substantive research work.
        let bob = Ctx::session("Bob", "prover");
        let s = ctx
            .tool(
                &bob,
                "search_knowledge",
                json!({"scope":"lemmas","query":"ring"}),
                110.0,
            )
            .await;
        assert_eq!(s["result"]["isError"], false);
        ctx.assert_working("Bob", 110.0);

        // Failed search (empty query rejected natively) -> connected only.
        let cara = Ctx::session("Cara", "prover");
        let bad_s = ctx
            .tool(
                &cara,
                "search_knowledge",
                json!({"scope":"lemmas","query":"  "}),
                120.0,
            )
            .await;
        assert_eq!(bad_s["result"]["isError"], true);
        ctx.assert_connected_not_working("Cara", 120.0);
    }

    #[tokio::test]
    async fn rbac_unknown_resolve_and_non_object_params_never_touch_presence() {
        let ctx = Ctx::new();
        let prover = Ctx::session("Pro", "prover");

        // Stage 1 canonical planner-only RBAC rejection.
        let r1 = ctx
            .tool(&prover, "manage_task", json!({"action":"create"}), 10.0)
            .await;
        assert_eq!(r1["error"]["code"], -32003);
        // Stage 3 resolved-target RBAC rejection (`list_work` -> `list_tasks`).
        let r2 = ctx
            .tool(&prover, "list_work", json!({"view":"tasks"}), 11.0)
            .await;
        assert_eq!(r2["error"]["code"], -32003, "{r2}");
        // Legacy planner tool RBAC rejection.
        let r3 = ctx.tool(&prover, "create_task", json!({}), 12.0).await;
        assert_eq!(r3["error"]["code"], -32003);
        // Admin tool RBAC rejection.
        let r4 = ctx
            .tool(
                &prover,
                "revoke_global_notice",
                json!({"notice_id":1}),
                13.0,
            )
            .await;
        assert_eq!(r4["error"]["code"], -32003);

        // Unknown tool, missing tool name, non-object arguments.
        let u1 = ctx.tool(&prover, "no_such_tool_xyz", json!({}), 14.0).await;
        assert_eq!(u1["error"]["code"], -32602);
        let u2 = ctx
            .rpc(
                &prover,
                json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"arguments":{}}}),
                15.0,
            )
            .await;
        assert!(matches!(u2, McpOutcome::Reply(ref r) if r["error"]["code"] == -32602));
        let u3 = ctx.rpc(&prover, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"claim_node","arguments":"not-an-object"}}), 16.0).await;
        assert!(matches!(u3, McpOutcome::Reply(ref r) if r["error"]["code"] == -32602));

        // Non-object top-level params on ping, tools/list, initialize, tools/call.
        for method in ["ping", "tools/list", "initialize", "tools/call"] {
            let out = ctx
                .rpc(
                    &prover,
                    json!({"jsonrpc":"2.0","id":2,"method":method,"params":[1,2]}),
                    20.0,
                )
                .await;
            assert!(
                matches!(out, McpOutcome::Reply(ref r) if r["error"]["code"] == -32602),
                "{method}"
            );
        }

        // orthogonal::resolve failures (after RBAC would pass, before note_mcp_activity).
        let f1 = ctx
            .tool(&prover, "manage_lease", json!({"action":"bogus"}), 30.0)
            .await;
        assert_eq!(f1["result"]["isError"], true);
        let f2 = ctx
            .tool(
                &prover,
                "search_knowledge",
                json!({"scope":"signatures","query":"x"}),
                31.0,
            )
            .await;
        assert_eq!(f2["result"]["isError"], true);
        // claim_node force_takeover without node_id fails orthogonal::resolve too.
        let f3 = ctx
            .tool(&prover, "claim_node", json!({"force_takeover":true}), 32.0)
            .await;
        assert_eq!(f3["result"]["isError"], true);

        // None of the above wrote tracker liveness/work or PG presence.
        assert_eq!(ctx.tracker.stored_len(), 0, "tracker must stay empty");
        assert_eq!(ctx.repo.presence_writes.load(Ordering::SeqCst), 0);

        // Notifications (no `id`) never record presence and return NotificationAccepted.
        let n1 = ctx
            .rpc(
                &prover,
                json!({"jsonrpc":"2.0","method":"ping","params":{}}),
                40.0,
            )
            .await;
        assert!(matches!(n1, McpOutcome::NotificationAccepted));
        let n2 = ctx.rpc(&prover, json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"search_knowledge","arguments":{"scope":"lemmas","query":"ring"}}}), 41.0).await;
        assert!(matches!(n2, McpOutcome::NotificationAccepted));
        assert_eq!(ctx.tracker.stored_len(), 0);
        assert_eq!(ctx.repo.presence_writes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn planner_only_ping_refreshes_general_liveness_not_prover_liveness_or_work() {
        let ctx = Ctx::new();
        let prover = Ctx::session("Multi", "prover");
        let planner_only = Ctx::session("Multi", "planner");

        let w = ctx
            .tool(
                &prover,
                "search_knowledge",
                json!({"scope":"lemmas","query":"ring"}),
                100.0,
            )
            .await;
        assert_eq!(w["result"]["isError"], false);
        ctx.assert_working("Multi", 100.0);
        assert!(ctx.entry("Multi", 100.0).unwrap().prover_connected);

        // Same member's planner-only session pings: general liveness refreshes
        // and S_W stays intact, while last_prover_seen_at stays at t=100.
        for now in [105.0, 200.0, 285.0] {
            let p = ctx
                .rpc(
                    &planner_only,
                    json!({"jsonrpc":"2.0","id":2,"method":"ping","params":{}}),
                    now,
                )
                .await;
            assert!(matches!(p, McpOutcome::Reply(ref r) if r["result"] == json!({})));
        }
        let e = ctx.entry("Multi", 285.0).unwrap();
        assert!(e.connected, "planner ping keeps general liveness");
        assert!(
            !e.prover_connected,
            "planner-only pings must not refresh prover TTL past 180s"
        );
        assert!(e.work_recent);
        assert_eq!(e.last_work_at, Some(100.0));
        assert_eq!(e.last_seen_at, 285.0);

        // After W also lapses (t0_work + 300 = 400), continued planner-only pings
        // keep the tracker entry alive in general terms but neither S_W nor H.
        ctx.rpc(
            &planner_only,
            json!({"jsonrpc":"2.0","id":3,"method":"ping","params":{}}),
            405.0,
        )
        .await;
        let after_w = ctx.entry("Multi", 410.0).unwrap();
        assert!(after_w.connected);
        assert!(!after_w.work_recent);
        assert!(!after_w.prover_connected);

        // One Prover ping restores `prover_connected` without touching S_W.
        ctx.rpc(
            &prover,
            json!({"jsonrpc":"2.0","id":4,"method":"ping","params":{}}),
            420.0,
        )
        .await;
        let re = ctx.entry("Multi", 421.0).unwrap();
        assert!(re.prover_connected && re.connected && !re.work_recent);
        assert_eq!(re.last_work_at, Some(100.0));

        // Out-of-order older Prover ping (t=200) cannot pull prover liveness back:
        // at t=585 age from 420 is 165s (<180), from 200 would be 385s (>=180).
        ctx.rpc(
            &prover,
            json!({"jsonrpc":"2.0","id":5,"method":"ping","params":{}}),
            200.0,
        )
        .await;
        let after_stale = ctx.entry("Multi", 585.0).unwrap();
        assert!(after_stale.prover_connected);
        assert_eq!(after_stale.last_seen_at, 420.0);
    }

    #[tokio::test]
    async fn ok_false_payload_never_updates_metadata_successful_work_does() {
        let mode = Arc::new(Mutex::new(DecompMode::Reject));
        let ctx = Ctx::with_decomp(mode.clone());
        let s = Ctx::session("Meta", "prover");
        let args = json!({
            "mode": "refinement",
            "node_id": "n1",
            "glue_proof": "by exact True.intro",
            "lease_epoch": 1,
            "submission_id": "sub-meta",
            "model_id": "gpt-6.2-astra",
            "harness": "codex",
            "child_specs": [
                {"node_id": "c1", "statement": "True"},
                {"node_id": "c2", "statement": "True"}
            ]
        });
        let rejected = ctx.tool(&s, "decompose_node", args.clone(), 100.0).await;
        assert_eq!(rejected["result"]["isError"], true, "{rejected}");
        let e = ctx.entry("Meta", 100.0).unwrap();
        assert_eq!(e.model_id, None);
        assert_eq!(e.harness, None);

        *mode.lock().unwrap() = DecompMode::Commit;
        let ok = ctx.tool(&s, "decompose_node", args, 110.0).await;
        assert_eq!(ok["result"]["isError"], false, "{ok}");
        let e = ctx.entry("Meta", 110.0).unwrap();
        assert_eq!(e.model_id.as_deref(), Some("gpt-6.2-astra"));
        assert_eq!(e.harness.as_deref(), Some("codex"));
    }
}
