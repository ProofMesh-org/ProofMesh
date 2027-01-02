mod repository;

use self::repository::RecRepo;
use crate::auth::AuthContext;
use crate::mcp::{McpConfig, McpOutcome, McpService, McpSession};
use crate::presence::tests::fixtures::{sample_lease, PreviewStub};
use crate::presence::{PresenceSnapshot, PresenceTracker};
use crate::verifier::{
    ExternalVerifierRuntime, McpDecompositionDispatchInput, McpDecompositionOutcome,
    McpProofDispatchInput,
};
use pm_domain::*;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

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
            DecompMode::Commit => Ok(McpDecompositionOutcome::Committed {
                outcome: Box::new(CommitDecompositionOutcome {
                    node_id: "n1".into(),
                    status: "DECOMPOSED".into(),
                    ..Default::default()
                }),
                did_commit: true,
            }),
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
        cfg.planner_tools = Some(Arc::new(PreviewStub));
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

#[tokio::test]
async fn only_notice_recipients_are_prompted_to_read_then_ack() {
    let ctx = Ctx::new();
    for (member, agent) in [(None, None), (Some("Ada"), None), (None, Some("Ada:1"))] {
        let session = McpSession::from_auth(AuthContext {
            member_id: member.map(str::to_owned),
            agent_id: agent.map(str::to_owned),
            ..Default::default()
        });
        let request = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}});
        let McpOutcome::Reply(response) = ctx.rpc(&session, request, 100.).await else {
            panic!("missing initialize response")
        };
        let prompt = response["result"]["instructions"].as_str().unwrap();
        let recipient = member.is_some() || agent.is_some();
        for hint in [
            "proofmesh/broadcasts",
            r#"notices(action="list", unread=true)"#,
            r#"notices(action="ack", notice_id=<id>)"#,
        ] {
            assert_eq!(prompt.contains(hint), recipient);
        }
    }
}

// Keep the original mcp::dispatch::presence::tests names in libtest.
include!("leases.rs");
include!("decomposition.rs");
include!("failure_and_search.rs");
include!("liveness.rs");
