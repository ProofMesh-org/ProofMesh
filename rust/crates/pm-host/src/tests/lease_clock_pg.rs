//! Request handling crosses lease expiry before the service starts dispatch.
use super::presence_pg::{mcp, send};
use super::run_with_pg_pool;
use crate::wiring::{HostMcpService, UnwiredReadService};
use async_trait::async_trait;
use axum::http::StatusCode;
use pm_data::{AuthRepository, DataError, NodeWriteRepository, PgRepositories};
use pm_domain::{
    ClaimNodeRequest, DomainError, GitHubMemberRecord, GitHubSessionRecord, MemberTokenRecord,
    ProverInstanceRecord,
};
use pm_router::{build_router, AppState, RouteGroup};
use pm_service::auth::AuthService;
use pm_service::mcp::McpConfig;
use pm_service::verifier::{
    ExternalVerifierApi, ExternalVerifierBridge, TrustedJobStatus, VerifierLeanPayload,
    VerifierRequestEnvelope,
};
use pm_service::{AdminSettingsService, McpService};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

const OLD_LEASE_AGE: Duration = Duration::from_millis(59_600);
const AUTH_DELAY: Duration = Duration::from_millis(520);

async fn advance_fixture_clock(by: Duration) {
    // Resume before SQL I/O so Tokio cannot auto-advance to the pool timeout.
    tokio::time::pause();
    tokio::time::advance(by).await;
    tokio::time::resume();
}

struct DelayedAuth(PgRepositories);

#[async_trait]
impl AuthRepository for DelayedAuth {
    async fn member_token(
        &self,
        _: &str,
        now: f64,
    ) -> Result<Option<MemberTokenRecord>, DataError> {
        // Anchor the fixture to the exact request timestamp. Leave old unreclaimed
        // with 400 ms remaining, no initial activity cap and a live session.
        let claim = |node: &str, at| ClaimNodeRequest {
            node_id: node.into(),
            agent_id: "Ada:1".into(),
            member_key: "Ada".into(),
            max_active_leases_per_member: Some(1),
            lease_ttl_seconds: 60.,
            available_minutes: Some(30),
            now: at,
            ..Default::default()
        };
        let old = self
            .0
            .claim_node(&claim("old", now - OLD_LEASE_AGE.as_secs_f64()), &|_| false)
            .await?;
        let after_delay = now + AUTH_DELAY.as_secs_f64();
        assert_eq!(old.lease_epoch, 1);
        assert!(old.lease_expires_at > now && old.lease_expires_at < after_delay);
        assert!(old.initial_activity_deadline_at.is_none());
        assert!(old.session_deadline_at.unwrap() > after_delay);

        advance_fixture_clock(AUTH_DELAY).await;
        self.0
            .claim_node(&claim("new", after_delay), &|_| false)
            .await?;
        Ok(Some(MemberTokenRecord {
            member_id: "Ada".into(),
            roles: vec!["prover".into()],
            ..Default::default()
        }))
    }

    async fn github_member(&self, _: &str) -> Result<Option<GitHubMemberRecord>, DataError> {
        unreachable!()
    }

    async fn github_session(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Option<GitHubSessionRecord>, DataError> {
        unreachable!()
    }

    async fn prover_instance(&self, _: &str) -> Result<Option<ProverInstanceRecord>, DataError> {
        unreachable!()
    }
}

struct NoEnqueue;

#[async_trait]
impl ExternalVerifierApi for NoEnqueue {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "env-test"))
    }

    async fn enqueue_trusted_lean(&self, _: &VerifierLeanPayload) -> Result<String, DomainError> {
        panic!("expired lease reached the verifier")
    }

    async fn enqueue_trusted_request(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        unreachable!()
    }

    async fn poll_trusted_status(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        unreachable!()
    }
}

async fn assert_expired(tool: Option<&'static str>, mut args: Value) {
    // Opt into lease_now's simulated fixture clock before the first claim.
    // Only AUTH_DELAY should count toward the router's request timer.
    advance_fixture_clock(OLD_LEASE_AGE).await;
    run_with_pg_pool("pm_lease_clock", move |pool, _| async move {
        sqlx::raw_sql(
            r#"INSERT INTO tasks(task_id, module_name, frozen_statement, imports, allowed_imports, backend)
               VALUES ('t','Demo','theorem t : True','["Mathlib"]','["Mathlib"]','lean');
               INSERT INTO nodes(node_id,task_id,statement,imports,difficulty,status)
               SELECT id,'t','theorem t : True','["Mathlib"]','normal','OPEN'
               FROM (VALUES ('old'),('new')) AS nodes(id);
               INSERT INTO prover_instances(member_id,slot,agent_id) VALUES ('Ada',1,'Ada:1');"#,
        )
        .execute(pool.pool())
        .await
        .unwrap();
        let repo = PgRepositories::new(pool.clone());
        let bridge = ExternalVerifierBridge::new(repo.clone(), Arc::new(NoEnqueue));
        let service = HostMcpService::new(
            Arc::new(AuthService::new(DelayedAuth(repo.clone()), Default::default())),
            Arc::new(McpService::new(repo.clone(), McpConfig::default().with_external_verifier(Arc::new(bridge)))),
            Arc::new(AdminSettingsService::new(repo, false)),
        );
        let app = build_router(
            AppState::new(Arc::new(UnwiredReadService))
                .with_routes([RouteGroup::Mcp].into_iter().collect())
                .with_mcp_service(Some(Arc::new(service))),
        );

        args["agent_id"] = json!("Ada:1");
        args["node_id"] = json!("old");
        if let Some(name) = tool {
            let (status, body) = mcp(&app, "member", "tools/call", json!({"name": name, "arguments": args})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["result"]["isError"], true, "{body}");
            assert!(body["result"]["content"][0]["text"].as_str().unwrap().contains("stale"), "{body}");
        } else {
            args["operation"] = json!("submit_proof");
            let (status, _, body) = send(&app, "POST", "/api/verification-jobs", Some("member"), Some(args), &[]).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert!(body.to_string().contains("stale"), "{body}");
        }

        let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM external_verification_jobs")
            .fetch_one(pool.pool()).await.unwrap();
        assert_eq!(jobs, 0);
        let active: Vec<String> = sqlx::query_scalar(
            "SELECT node_id FROM proof_quota WHERE NOT released AND quota_until >
             (SELECT lease_started_at FROM nodes WHERE node_id = 'new')",
        )
        .fetch_all(pool.pool()).await.unwrap();
        assert_eq!(active, ["new"]);
    }).await;
}

fn final_args() -> Value {
    json!({"proof_body":"by trivial","lease_epoch":1,"submission_id":"final"})
}

#[tokio::test]
async fn delayed_mcp_final_cannot_reserve_reused_slot() {
    assert_expired(Some("submit_proof"), final_args()).await;
}

#[tokio::test]
async fn delayed_http_final_cannot_reserve_reused_slot() {
    assert_expired(None, final_args()).await;
}

#[tokio::test]
async fn delayed_renew_cannot_revive_reused_slot() {
    assert_expired(Some("manage_lease"), json!({"action":"renew"})).await;
}

#[tokio::test]
async fn delayed_checkpoint_cannot_revive_reused_slot() {
    assert_expired(
        Some("save_checkpoint"),
        json!({"checkpoint":"by trivial","release":false}),
    )
    .await;
}
