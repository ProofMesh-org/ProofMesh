//! Recover a completed proof tree after restart and verify merge reconciliation.
use async_trait::async_trait;
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::{
    DomainError, MultiMergeExportFrame, MultiMergeReceiptPayload, MultiMergeTopologyNode,
    MERGE_MODE_MULTI_FILE, MERGE_MODE_SINGLE_FILE,
};
use pm_service::verifier::assembly::multi_file::{
    render_audit_module, render_contract_module, render_node_module, render_root_module,
    render_shared_module, validate_and_order_topology, MultiFileManifestBuilder, MultiFileTaskPlan,
};
use pm_service::verifier::reconciler::MergeSweep;
use pm_service::verifier::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

async fn task_merge_state(pool: &PgPoolHandle, task_id: &str) -> (String, Option<String>) {
    sqlx::query_as("SELECT status, merged_source FROM tasks WHERE task_id = $1")
        .bind(task_id)
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

#[derive(Default)]
struct Verifier(
    Mutex<Option<VerifierLeanPayload>>,
    Vec<TrustedJobStatus>,
    AtomicUsize,
);

#[async_trait]
impl ExternalVerifierApi for Verifier {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "lean436"))
    }
    async fn enqueue_trusted_lean(&self, p: &VerifierLeanPayload) -> Result<String, DomainError> {
        assert!(!p.allow_sorry);
        assert!(self.0.lock().unwrap().replace(p.clone()).is_none());
        Ok("queued".into())
    }
    async fn poll_trusted_status(
        &self,
        r: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        let poll = self.2.fetch_add(1, Ordering::SeqCst);
        if !self.1.is_empty() {
            return Ok(self.1[poll.min(self.1.len() - 1)].clone());
        }
        let guard = self.0.lock().unwrap();
        let Some(p) = guard.as_ref() else {
            return Err(DomainError::NotFound("not queued".into()));
        };
        assert_eq!(&p.request, r);
        Ok(TrustedJobStatus::Completed {
            outcome: "passed".into(),
            trusted: true,
            verified: true,
            failure_class: None,
            receipt_json: serde_json::Value::Null,
        })
    }
    async fn enqueue_trusted_request(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        unreachable!()
    }
}

fn completed(failure_class: Option<&str>, trusted: bool) -> TrustedJobStatus {
    TrustedJobStatus::Completed {
        outcome: if failure_class.is_none() {
            "passed"
        } else {
            "failed"
        }
        .into(),
        trusted,
        verified: failure_class.is_none(),
        failure_class: failure_class.map(str::to_owned),
        receipt_json: serde_json::Value::Null,
    }
}

async fn merge_fixture() -> Option<(PgPoolHandle, PgPoolHandle, String)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return None;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce).unwrap();
    let schema = format!("merge_retry_{}", hex::encode(nonce));
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect_isolated(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,merge_version) VALUES ('L-test','Conjectures.Erdos.Test','True','[]','lean',1)").execute(pool.pool()).await.unwrap();
    sqlx::query("INSERT INTO nodes(task_id,node_id,status,statement,imports,verified_body) VALUES ('L-test','root','VERIFIED','True','[]','by trivial')").execute(pool.pool()).await.unwrap();
    Some((admin, pool, schema))
}

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("preflight.rs");
include!("recovery.rs");
include!("versioning.rs");
include!("multi_file.rs");
include!("closure.rs");
