//! #1418: continuous hold time across retained children and two-phase preemption.

use async_trait::async_trait;
use pm_data::{
    DataError, ExternalVerifierRepository, NodeWriteRepository, PgPoolConfig, PgPoolHandle,
    PgRepositories,
};
use pm_domain::{
    ChildNodeSpec, ClaimNodeRequest, CommitDecompositionOutcome, CommitDecompositionRequest,
    CreateExternalVerificationJobRequest, DomainError, RequestPreemption, SaveCheckpointRequest,
};
use pm_service::auth::AuthContext;
use pm_service::mcp::{McpConfig, McpOutcome, McpService, McpSession};
use pm_service::verifier::{
    ExternalVerifierApi, ExternalVerifierBridge, TrustedJobStatus, VerifierLeanPayload,
    VerifierRequestEnvelope,
};
use serde_json::{json, Value};
use std::{future::Future, sync::Arc, time::Duration};

const START: f64 = 100.;
const REQUEST: f64 = START + 3600.;
const TRANSFER: f64 = REQUEST + 100.;

struct Fixture {
    pool: PgPoolHandle,
    repo: PgRepositories,
    admin: PgPoolHandle,
    schema: String,
}

impl Fixture {
    async fn new() -> Option<Self> {
        let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
            assert_ne!(
                std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
                Ok("1"),
                "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
            );
            return None;
        };
        let mut nonce = [0; 8];
        getrandom::getrandom(&mut nonce).unwrap();
        let schema = format!("pm_preempt_keep_{}", hex::encode(nonce));
        let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
            .await
            .unwrap();
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(admin.pool())
            .await
            .unwrap();
        let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
            .await
            .unwrap();
        pm_data::apply_schema_migrations(&pool, &pm_data::load_schema_bundle().unwrap(), START)
            .await
            .unwrap();
        sqlx::raw_sql(
            r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
               VALUES ('t','Demo','2 + 2 = 4','["Init"]','lean');
               INSERT INTO nodes(task_id,node_id,status,statement,imports)
               VALUES ('t','root','OPEN','2 + 2 = 4','[]'),
                      ('t','shared','VERIFIED','2 < 3','[]')"#,
        )
        .execute(pool.pool())
        .await
        .unwrap();
        let repo = PgRepositories::new(pool.clone());
        repo.claim_node(&claim("root", "Ada", START), &|_| false)
            .await
            .unwrap();
        Some(Self {
            pool,
            repo,
            admin,
            schema,
        })
    }

    async fn finish(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }

    async fn request_parent(&self) {
        self.repo
            .request_preemption(&request("root", REQUEST), &|_| false)
            .await
            .unwrap();
    }

    async fn assert_request(&self, expected: &str) {
        let rows: Vec<(String, i32, String)> =
            sqlx::query_as("SELECT node_id, lease_epoch, status FROM lease_preemption_requests")
                .fetch_all(self.pool.pool())
                .await
                .unwrap();
        assert_eq!(rows, [("root".into(), 1, expected.into())]);
    }

    // Settlement uses the post-lock time, so compare against the actual session start.
    async fn assert_kept(&self, id: &str, agent: &str, inherited: Option<f64>) {
        let (start, session, expiry, deadline): (f64, f64, f64, f64) = sqlx::query_as(
            "SELECT n.lease_started_at, s.started_at, n.lease_expires_at, n.initial_activity_deadline_at
             FROM nodes n JOIN contribution_sessions s USING(node_id,lease_epoch)
             WHERE n.node_id=$1 AND n.claimed_by=$2 AND n.status='LEASED' AND n.lease_epoch=1
               AND s.agent_id=$2 AND s.outcome='ACTIVE' AND s.last_activity_at=s.started_at
               AND n.lease_cooldown_started_at IS NULL AND n.verifying_job_id IS NULL
               AND EXISTS (SELECT 1 FROM nodes WHERE node_id='root' AND status='DECOMPOSED'
                           AND claimed_by IS NULL AND lease_started_at IS NULL)",
        )
        .bind(id)
        .bind(agent)
        .fetch_one(self.pool.pool())
        .await
        .unwrap();
        assert!(session >= REQUEST);
        assert_eq!(start, inherited.unwrap_or(session));
        assert_eq!(deadline, session + 600.);
        assert_eq!(expiry, deadline);
    }
}

fn claim(node: &str, member: &str, now: f64) -> ClaimNodeRequest {
    ClaimNodeRequest {
        node_id: node.into(),
        member_key: member.into(),
        agent_id: format!("{member}:1"),
        model_id: "gpt-6-astra".into(),
        allowed_tiers: vec!["C".into(), "B".into(), "A".into(), "S".into()],
        lease_ttl_seconds: 20_000.,
        now,
        ..Default::default()
    }
}

fn request(node: &str, now: f64) -> RequestPreemption {
    RequestPreemption {
        claim: claim(node, "Bob", now),
        hold_threshold_seconds: 3600.,
        grace_seconds: 100.,
        claim_window_seconds: 100.,
    }
}

fn refinement(now: f64) -> CommitDecompositionRequest {
    CommitDecompositionRequest {
        operation: "submit_refinement".into(),
        parent_node_id: "root".into(),
        member_key: "Ada".into(),
        agent_id: "Ada:1".into(),
        lease_epoch: Some(1),
        expected_version: Some(1),
        glue_proof: "by decide".into(),
        children: vec![ChildNodeSpec {
            node_id: "child".into(),
            statement: "1 + 1 = 2".into(),
            difficulty: "normal".into(),
            ..Default::default()
        }],
        shared_child_ids: vec!["shared".into()],
        keep_child_id: Some("child".into()),
        keep_fallback: "rollback".into(),
        lease_ttl_seconds: 1800.,
        initial_activity_ttl_seconds: 600.,
        submission_id: Some("split".into()),
        request_digest: Some("a".repeat(64)),
        now,
        ..Default::default()
    }
}

// Keep the test names at the integration crate root for --exact.
include!("races.rs");
include!("auto_close.rs");
include!("lease_retention.rs");
