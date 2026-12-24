//! Issue #1164 administrator recovery against PostgreSQL 16.
#[path = "pg_admin_retry_recovery/negative.rs"]
mod negative;

use async_trait::async_trait;
use pm_data::{
    ExternalVerifierRepository, LeaseReclaimer, PgPoolConfig, PgPoolHandle, PgRepositories,
};
use pm_domain::DomainError;
use pm_service::{
    auth::AuthContext,
    verifier::{
        ExternalVerifierApi, ExternalVerifierBridge, ExternalVerifierRuntime,
        McpProofDispatchInput, TrustedJobStatus, VerifierLeanPayload, VerifierRequestEnvelope,
    },
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const NOW: f64 = 1_700_000_500.0;

struct Cleanup {
    admin: PgPoolHandle,
    schema: String,
}
impl Cleanup {
    async fn finish(self) {
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}

async fn fixture() -> Option<(PgPoolHandle, Cleanup)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        return None;
    };
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce).unwrap();
    let schema = format!("pm_recovery_{}", hex::encode(nonce));
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect_isolated(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(&pool, &pm_data::load_schema_bundle().unwrap(), NOW - 5000.0)
        .await
        .unwrap();
    Some((pool, Cleanup { admin, schema }))
}

#[derive(Default)]
struct RecordingVerifier {
    enqueues: Mutex<usize>,
    fail_enqueue: Mutex<bool>,
    fault_on_poll: Mutex<bool>,
}
#[async_trait]
impl ExternalVerifierApi for RecordingVerifier {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "test-env"))
    }
    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        assert_eq!(
            payload.submitter_member_id.as_deref(),
            Some("original-author")
        );
        assert!(!payload.allow_sorry);
        *self.enqueues.lock().unwrap() += 1;
        if *self.fail_enqueue.lock().unwrap() {
            return Err(DomainError::ServiceUnavailable("offline".into()));
        }
        Ok(payload.request.request_id.clone())
    }
    async fn enqueue_trusted_request(
        &self,
        _req: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        Err(DomainError::Internal("unexpected legacy enqueue".into()))
    }
    async fn poll_trusted_status(
        &self,
        _req: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        if *self.fault_on_poll.lock().unwrap() {
            Ok(TrustedJobStatus::Completed {
                outcome: "infra_fault".into(),
                trusted: false,
                failure_class: Some("environment".into()),
                verified: false,
                receipt_json: json!({"detail":"worker unavailable"}),
            })
        } else {
            Ok(TrustedJobStatus::Completed {
                outcome: "passed".into(),
                trusted: true,
                failure_class: None,
                verified: true,
                receipt_json: json!({"worker_id":"independent-worker"}),
            })
        }
    }
}

fn admin_auth() -> AuthContext {
    AuthContext {
        member_id: Some("operator".into()),
        primary_role: Some("admin".into()),
        roles: ["admin".to_string()].into(),
        ..Default::default()
    }
}

async fn seed_active_author(pool: &PgPoolHandle) {
    sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) VALUES ('recovery-task','Demo','True','[]','lean')")
        .execute(pool.pool()).await.unwrap();
    sqlx::query("INSERT INTO nodes(task_id,node_id,statement,imports,status,difficulty,claimed_by,lease_expires_at,lease_epoch,model_id,model_family,harness,harness_version,depends_on) VALUES ('recovery-task','recovery-node','True','[]','LEASED','normal','original-author:agent',$1,4,'model','family','cli','1','[]')")
        .bind(NOW + 1000.0).execute(pool.pool()).await.unwrap();
    sqlx::query("INSERT INTO contribution_sessions(task_id,node_id,node_version,lease_epoch,agent_id,member_key,model_id,model_family,harness,harness_version,started_at,last_activity_at) VALUES ('recovery-task','recovery-node',1,4,'original-author:agent','original-author','model','family','cli','1',$1,$1)")
        .bind(NOW - 900.0).execute(pool.pool()).await.unwrap();
}

async fn failed_submission(
    pool: &PgPoolHandle,
    bridge: &ExternalVerifierBridge<PgRepositories>,
    api: &RecordingVerifier,
) -> String {
    seed_active_author(pool).await;
    *api.fault_on_poll.lock().unwrap() = true;
    let payload = json!({"proof_body":"by trivial","helpers":"","tokens":[3,4,7]});
    let dispatched = bridge
        .dispatch_mcp_proof(McpProofDispatchInput {
            operation: "submit_proof".into(),
            node_id: "recovery-node".into(),
            proof_body: "by trivial".into(),
            helpers: String::new(),
            imports: None,
            agent_id: "original-author:agent".into(),
            member_id: "original-author".into(),
            authenticated_member: Some("original-author".into()),
            instance_session: None,
            primary_role: Some("prover".into()),
            lease_epoch: Some(4),
            submission_id: Some("original-submission".into()),
            explicit_submission: true,
            request_digest: pm_service::mcp::submission_payload_digest(&payload),
            payload_json: payload.to_string(),
            lease_ttl_seconds: 1200.0,
            now: NOW,
        })
        .await
        .unwrap();
    assert!(
        dispatched.pending,
        "newly dispatched verifier job should begin pending"
    );
    assert_eq!(bridge.reconcile_pending_mcp_jobs(NOW + 1.0).await, 1);
    let source = PgRepositories::new(pool.clone())
        .get_external_job(&dispatched.job_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!source.pending);
    assert_eq!(
        source
            .result_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap()["outcome"],
        "infra_fault"
    );

    // Production lease reclaimer closes the author session and reopens the node.
    sqlx::query("UPDATE nodes SET lease_expires_at=$1 WHERE node_id='recovery-node'")
        .bind(NOW - 1.0)
        .execute(pool.pool())
        .await
        .unwrap();
    let report = PgRepositories::new(pool.clone())
        .reclaim_if_leader(NOW)
        .await
        .unwrap();
    assert_eq!(report.expired_nodes, 1);
    source.job_id
}

#[tokio::test]
async fn admin_preview_is_read_only_and_execution_recovery_preserves_author_attribution() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = Arc::new(RecordingVerifier::default());
    let bridge = ExternalVerifierBridge::new(PgRepositories::new(pool.clone()), api.clone());
    let repo = PgRepositories::new(pool.clone());
    let source_id = failed_submission(&pool, &bridge, &api).await;
    let source = repo.get_external_job(&source_id).await.unwrap().unwrap();
    let ids = vec![source.job_id.clone()];
    let admin = admin_auth();
    let source_before: String =
        sqlx::query_scalar("SELECT payload_json FROM external_verification_jobs WHERE job_id=$1")
            .bind(&source.job_id)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    let before = sqlx::query_as::<_, (String, Option<String>, i32, i64)>(
        "SELECT status,claimed_by,lease_epoch,(SELECT count(*) FROM contribution_sessions WHERE node_id='recovery-node') FROM nodes WHERE node_id='recovery-node'")
        .fetch_one(pool.pool()).await.unwrap();
    let preview = bridge
        .recover_submissions(&admin, &ids, false, NOW + 1.0)
        .await
        .unwrap();
    assert_eq!(preview["items"][0]["status"], "eligible", "{preview}");
    let after_preview = sqlx::query_as::<_, (String, Option<String>, i32, i64)>(
        "SELECT status,claimed_by,lease_epoch,(SELECT count(*) FROM contribution_sessions WHERE node_id='recovery-node') FROM nodes WHERE node_id='recovery-node'")
        .fetch_one(pool.pool()).await.unwrap();
    assert_eq!(
        after_preview, before,
        "preview must not claim or create contribution rows"
    );
    assert_eq!(
        *api.enqueues.lock().unwrap(),
        1,
        "preview made no outbound dispatch"
    );
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM external_verification_jobs WHERE payload_json::jsonb ? 'recovery'")
        .fetch_one(pool.pool()).await.unwrap(), 0);

    *api.fault_on_poll.lock().unwrap() = false;
    let executed = bridge
        .recover_submissions(&admin, &ids, true, NOW + 2.0)
        .await
        .unwrap();
    assert_eq!(executed["items"][0]["status"], "submitted", "{executed}");
    assert_eq!(*api.enqueues.lock().unwrap(), 2);
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT payload_json FROM external_verification_jobs WHERE job_id=$1"
        )
        .bind(&source.job_id)
        .fetch_one(pool.pool())
        .await
        .unwrap(),
        source_before,
        "source stays immutable"
    );
    let recovery_id = executed["items"][0]["new_job_id"].as_str().unwrap();
    let recovery_payload: Value = sqlx::query_scalar(
        "SELECT payload_json::jsonb FROM external_verification_jobs WHERE job_id=$1",
    )
    .bind(recovery_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(recovery_payload["recovery"]["source_job_id"], source.job_id);
    assert_eq!(recovery_payload["recovery"]["operator"], "operator");
    let state = sqlx::query_as::<_, (String, Option<String>, i32, i64)>(
        "SELECT status,claimed_by,lease_epoch,(SELECT count(*) FROM contribution_sessions WHERE node_id='recovery-node') FROM nodes WHERE node_id='recovery-node'")
        .fetch_one(pool.pool()).await.unwrap();
    assert_eq!(state.0, "LEASED");
    assert_eq!(
        state.1, None,
        "admin recovery must not claim the author's lease"
    );
    assert_eq!(state.2, before.2 + 1);
    assert_eq!(
        state.3, before.3,
        "reservation must not double-count author contribution"
    );

    let repeated = bridge
        .recover_submissions(&admin, &ids, true, NOW + 3.0)
        .await
        .unwrap();
    assert_eq!(repeated["items"][0]["status"], "skipped", "{repeated}");
    assert_eq!(*api.enqueues.lock().unwrap(), 2);
    let _ = tokio::join!(
        bridge.reconcile_pending_mcp_jobs(NOW + 4.0),
        bridge.reconcile_pending_mcp_jobs(NOW + 4.0)
    );
    assert_eq!(bridge.reconcile_pending_mcp_jobs(NOW + 5.0).await, 0);
    let settled = repo.get_external_job(recovery_id).await.unwrap().unwrap();
    assert!(!settled.pending);
    let result: Value = serde_json::from_str(settled.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(result["verified"], true, "{result}");
    assert_eq!(
        repo.get_external_job(&source_id).await.unwrap().unwrap(),
        source
    );
    let proof: (String, String, String) = sqlx::query_as(
        "SELECT status,contributor,verified_body FROM nodes WHERE node_id='recovery-node'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        proof,
        (
            "VERIFIED".into(),
            "original-author:agent".into(),
            "by trivial".into()
        )
    );
    let credit:Vec<(String,String,String,i64)> = sqlx::query_as("SELECT member_key,agent_id,model_id,reported_total_tokens::bigint FROM contribution_sessions WHERE outcome='VERIFIED'").fetch_all(pool.pool()).await.unwrap();
    assert_eq!(
        credit,
        vec![(
            "original-author".into(),
            "original-author:agent".into(),
            "model".into(),
            7
        )]
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM submission_receipts")
            .fetch_one(pool.pool())
            .await
            .unwrap(),
        1
    );
    let nodes = sqlx::query_scalar::<_, sqlx::types::Json<pm_domain::ContributionNode>>(
        "SELECT to_jsonb(n) FROM nodes n",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap()
    .into_iter()
    .map(|n| n.0)
    .collect::<Vec<_>>();
    let weights = pm_service::live::settlement_weights(&nodes).unwrap();
    assert_eq!(weights, [("original-author", 6_000_000)].into());
    cleanup.finish().await;
}
