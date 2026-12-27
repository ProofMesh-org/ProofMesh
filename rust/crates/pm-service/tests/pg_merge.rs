//! Recover a completed proof tree after restart and verify merge reconciliation.
use async_trait::async_trait;
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::{
    DomainError, MultiMergeExportFrame, MultiMergeReceiptPayload, MultiMergeTopologyNode,
    MERGE_MODE_MULTI_FILE, MERGE_MODE_SINGLE_FILE,
};
use pm_service::verifier::assembly::multi_file::{
    render_audit_module, render_node_module, render_root_module, render_shared_module,
    validate_and_order_topology, MultiFileManifestBuilder, MultiFileTaskPlan,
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

#[tokio::test]
async fn preflight_pending_keeps_active_and_retries_same_request() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let verifier = Arc::new(Verifier(
        Mutex::new(None),
        vec![
            TrustedJobStatus::Pending {
                state: "queued".into(),
            },
            completed(None, true),
        ],
        AtomicUsize::new(0),
    ));
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    assert_eq!(
        bridge.reconcile_merge(&mut String::new()).await.unwrap(),
        MergeSweep::Pending
    );
    assert_eq!(verifier.2.load(Ordering::SeqCst), 1);
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "ACTIVE");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        bridge.reconcile_merge(&mut String::new()).await.unwrap(),
        MergeSweep::Applied
    );
    assert_eq!(verifier.2.load(Ordering::SeqCst), 2);
    assert_eq!(
        task_merge_state(&pool, "L-test").await.0,
        "PREFLIGHT_PASSED"
    );
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn preflight_not_found_enqueues_then_retries_after_backoff() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let verifier = Arc::new(Verifier(Mutex::new(None), Vec::new(), AtomicUsize::new(0)));
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    assert_eq!(
        bridge.reconcile_merge(&mut String::new()).await.unwrap(),
        MergeSweep::Enqueued
    );
    assert_eq!(verifier.2.load(Ordering::SeqCst), 1);
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "ACTIVE");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        bridge.reconcile_merge(&mut String::new()).await.unwrap(),
        MergeSweep::Applied
    );
    assert_eq!(verifier.2.load(Ordering::SeqCst), 2);
    assert_eq!(
        task_merge_state(&pool, "L-test").await.0,
        "PREFLIGHT_PASSED"
    );
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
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

#[tokio::test]
async fn preflight_infra_fault_not_run_and_untrusted_rejection_retry_past_three_attempts() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let verifier = Arc::new(Verifier(
        Mutex::new(None),
        vec![
            completed(Some("infra_fault"), true),
            completed(Some("not_run"), true),
            completed(Some("proof_rejected"), false),
            completed(None, true),
        ],
        AtomicUsize::new(0),
    ));
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    for attempt in 1..=3 {
        bridge.reconcile_merge(&mut String::new()).await.unwrap();
        assert_eq!(verifier.2.load(Ordering::SeqCst), attempt);
        let (status, source) = task_merge_state(&pool, "L-test").await;
        assert_eq!(status, "ACTIVE");
        assert!(source.is_none());
        assert!(repo.next_merge_task("").await.unwrap().is_some());
        bridge.reconcile_merge(&mut String::new()).await.unwrap();
        assert_eq!(
            verifier.2.load(Ordering::SeqCst),
            attempt,
            "backoff must suppress polling"
        );
        tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
    }
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 4);
    let (status, source) = task_merge_state(&pool, "L-test").await;
    assert_eq!(status, "PREFLIGHT_PASSED");
    assert!(source.is_some());
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn preflight_trusted_proof_rejected_is_terminal() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let verifier = Arc::new(Verifier(
        Mutex::new(None),
        vec![completed(Some("proof_rejected"), true)],
        AtomicUsize::new(0),
    ));
    ExternalVerifierBridge::new(repo.clone(), verifier)
        .reconcile_merge(&mut String::new())
        .await
        .unwrap();
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "MERGE_FAILED");
    assert!(repo.next_merge_task("").await.unwrap().is_none());
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn preflight_exhausted_retry_resets_on_new_generation() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let verifier = Arc::new(Verifier(
        Mutex::new(None),
        vec![TrustedJobStatus::Exhausted],
        AtomicUsize::new(0),
    ));
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "ACTIVE");
    sqlx::query("UPDATE tasks SET merge_version=2 WHERE task_id='L-test'")
        .execute(pool.pool())
        .await
        .unwrap();
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 2);
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn preflight_recovers_terminal_dag_and_fences_stale_results() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce).unwrap();
    let schema = format!("merge_{}", hex::encode(nonce));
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
    let repo = PgRepositories::new(pool.clone());
    for statement in [
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,merge_version)
         VALUES ('L-test','Conjectures.Erdos.Test','True','[]','lean',1)",
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,glue_proof,verified_body) VALUES
         ('L-test','root',NULL,'DECOMPOSED','True','[]','by exact branch',NULL),
         ('L-test','branch','root','DECOMPOSED','True','[]','by exact shared',NULL),
         ('L-test','shared','root','VERIFIED','True','[]',NULL,'by trivial'),
         ('L-test','old','root','PRUNED','False','[]',NULL,NULL)",
        "INSERT INTO node_edges(task_id,parent_id,child_id) VALUES ('L-test','branch','shared')",
    ] {sqlx::query(statement).execute(pool.pool()).await.unwrap();}
    let mut stale = repo.next_merge_task("").await.unwrap().unwrap();
    stale.merge_version += 1;
    assert!(!repo.finish_merge(&stale, Err("stale")).await.unwrap());
    let verifier = Arc::new(Verifier::default());
    let bridge = || ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    bridge().reconcile_merge(&mut String::new()).await.unwrap();
    assert!(task_merge_state(&pool, "L-test").await.1.is_none());
    let payload = verifier.0.lock().unwrap().clone().unwrap();
    assert_eq!(
        payload.signatures,
        ["theorem Conjectures.Erdos.Test : (True)"]
    );
    assert_eq!(payload.source.matches("theorem goal").count(), 3);
    assert!(!payload.source.contains("False"));
    if let Ok(lean) = std::env::var("PROOFMESH_TEST_LEAN") {
        use std::io::Write;
        let mut child = std::process::Command::new(lean)
            .arg("--stdin")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.source.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    }
    let current = repo.next_merge_task("").await.unwrap().unwrap();
    // Persisted `task_merge_retries` enforces `PENDING_POLL_MIN_INTERVAL` across
    // fresh bridge instances (restarts / sibling replicas) before allowing retry.
    bridge().reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 1);
    tokio::time::sleep(Duration::from_secs(1)).await;
    bridge().reconcile_merge(&mut String::new()).await.unwrap();
    assert!(!repo.finish_merge(&current, Err("late")).await.unwrap());
    assert!(repo.next_merge_task("").await.unwrap().is_none());
    let (status, source) = task_merge_state(&pool, "L-test").await;
    assert_eq!(status, "PREFLIGHT_PASSED");
    assert_eq!(source.as_ref(), Some(&payload.source));
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn next_merge_task_skips_nodeless_or_all_pruned_tasks_without_failing() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    sqlx::query("UPDATE nodes SET status='PRUNED' WHERE task_id='L-test'")
        .execute(pool.pool())
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone());
    assert!(repo.next_merge_task("").await.unwrap().is_none());
    let verifier = Arc::new(Verifier::default());
    ExternalVerifierBridge::new(repo.clone(), verifier.clone())
        .reconcile_merge(&mut String::new())
        .await
        .unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 0);
    let status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE task_id='L-test'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(status, "ACTIVE");
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn preflight_pending_after_transient_faults_does_not_sleep_exponential_backoff() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let verifier = Arc::new(Verifier(
        Mutex::new(None),
        vec![
            completed(Some("infra_fault"), true),
            completed(Some("infra_fault"), true),
            TrustedJobStatus::Pending {
                state: "queued".into(),
            },
            completed(None, true),
        ],
        AtomicUsize::new(0),
    ));
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    // Attempt 1 fault -> 1s backoff; attempt 2 fault -> 2s backoff.
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    // Attempt 3 returns Pending: must poll again after 1s, NOT 4s exponential backoff.
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 3);
    tokio::time::sleep(Duration::from_secs(1)).await;
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 4);
    assert_eq!(
        task_merge_state(&pool, "L-test").await.0,
        "PREFLIGHT_PASSED"
    );
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

// Run alone against the disposable two-lane fixture in tests/closure_e2e.py.
#[tokio::test]
#[cfg(closure_e2e)]
async fn live_closure_precedes_independent_full() {
    let (admin, pool, schema) = merge_fixture().await.unwrap();
    let repo = PgRepositories::new(pool.clone());
    let env = |name: &str| std::env::var(format!("PM_TEST_L1_{name}")).unwrap();
    let api = HttpExternalVerifier::new(ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url: env("URL"),
            submit_token: env("SUBMIT_TOKEN"),
            receipt_key: env("RECEIPT_KEY"),
            fallback_receipt_keys: vec![],
            worker_id: "worker".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: Default::default(),
            same_host_plans: None,
        }),
        reconcile_interval: Duration::from_secs(1),
    })
    .unwrap();
    let bridge = ExternalVerifierBridge::new(repo.clone(), Arc::new(api));
    // A task whose frozen theorem is itself the only verified leaf exercises
    // the one-module closure path independently of decomposition/glue.
    sqlx::raw_sql(r#"
        UPDATE tasks SET module_name='SingleLeaf',frozen_statement='theorem singleLeaf (n : Nat) : n + 0 = n',
            imports='["Init"]',allowed_imports='["Init"]' WHERE task_id='L-test';
        UPDATE nodes SET statement='theorem singleLeaf (n : Nat) : n + 0 = n',status='VERIFIED',
            verified_body='by simp',glue_proof=NULL WHERE node_id='root';
        INSERT INTO verifications(node_id,lease_epoch,tier,backend,ok,guard_ok,duration_ms,lean_error_digest,verifiable_fact,compiler_checked)
            SELECT node_id,lease_epoch,'L1','lean',1,1,0,'','single leaf L1 evidence',1 FROM nodes WHERE task_id='L-test';
    "#).execute(pool.pool()).await.unwrap();
    wait_for_preflight(&bridge, &pool, "L-test").await;

    // The diamond shares one prerequisite between two branches. The closure
    // should contain four modules and still be followed by one independent FULL.
    sqlx::raw_sql(r#"
        INSERT INTO tasks(task_id,module_name,frozen_statement,imports,allowed_imports,backend,merge_version)
            VALUES ('D-test','Diamond','theorem diamond (n : Nat) : n = n','["Init"]','["Init"]','lean',1);
        INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,glue_proof,verified_body,depends_on) VALUES
            ('D-test','diamond-root',NULL,'DECOMPOSED','theorem diamond (n : Nat) : n = n','[]','by exact @lhs',NULL,'[]'),
            ('D-test','lhs','diamond-root','DECOMPOSED','theorem lhsGoal (n : Nat) : n = n','[]','by exact @base',NULL,'[]'),
            ('D-test','rhs','diamond-root','DECOMPOSED','theorem rhsGoal (n : Nat) : n = n','[]','by exact @base',NULL,'[]'),
            ('D-test','base','lhs','VERIFIED','theorem baseGoal (n : Nat) : n = n','[]',NULL,'by rfl','[]');
        INSERT INTO node_edges(task_id,parent_id,child_id) VALUES ('D-test','rhs','base');
        INSERT INTO verifications(node_id,lease_epoch,tier,backend,ok,guard_ok,duration_ms,lean_error_digest,verifiable_fact,compiler_checked)
            SELECT node_id,lease_epoch,CASE WHEN status='DECOMPOSED' THEN 'GLUE' ELSE 'L1' END,'lean',1,1,0,'','diamond fixture evidence',1 FROM nodes WHERE task_id='D-test';
    "#).execute(pool.pool()).await.unwrap();
    wait_for_preflight(&bridge, &pool, "D-test").await;

    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[cfg(closure_e2e)]
async fn wait_for_preflight(
    bridge: &ExternalVerifierBridge<PgRepositories>,
    pool: &PgPoolHandle,
    task_id: &str,
) {
    let mut cursor = String::new();
    for _ in 0..100 {
        bridge.reconcile_merge(&mut cursor).await.unwrap();
        let (status, source) = task_merge_state(pool, task_id).await;
        if status != "ACTIVE" {
            assert_eq!(status, "PREFLIGHT_PASSED", "task {task_id}");
            assert!(
                source.is_some(),
                "task {task_id} should store the FULL-checked source"
            );
            let facts: Vec<String> = sqlx::query_scalar(
                "SELECT v.verifiable_fact FROM verifications v JOIN nodes n ON n.node_id=v.node_id
                 WHERE n.task_id=$1 AND v.tier='FULL'",
            )
            .bind(task_id)
            .fetch_all(pool.pool())
            .await
            .unwrap();
            assert_eq!(facts.len(), 1, "expected one FULL record for {task_id}");
            let fact = &facts[0];
            assert!(fact.starts_with("Trusted full-file Lean preflight merge-"));
            assert!(fact.contains("internal closure closure-"));
            assert!(fact.contains("artifacts=\"sha256:"));
            assert!(fact.contains(" receipt="));
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("task {task_id} did not complete closure and FULL verification");
}

#[tokio::test]
async fn revoked_node_fences_even_identical_source() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let stale = repo.next_merge_task("").await.unwrap().unwrap();
    sqlx::query("UPDATE nodes SET version=version+1 WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(!repo
        .finish_merge(&stale, Ok(("old", "expired")))
        .await
        .unwrap());
    assert!(!repo
        .finish_merge(&stale, Err("old rejection"))
        .await
        .unwrap());
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "ACTIVE");
    // A concurrent promotion can preserve the graph and merge version.
    let current = repo.next_merge_task("").await.unwrap().unwrap();
    sqlx::query("UPDATE tasks SET merge_mode='multi_file' WHERE task_id='L-test'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(!repo
        .finish_merge(&current, Ok(("old", "expired")))
        .await
        .unwrap());
    assert!(!repo.finish_merge(&current, Err("late")).await.unwrap());
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "ACTIVE");
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn preflight_recovers_historical_merged_task_into_preflight_passed() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    sqlx::query(
        "UPDATE tasks SET status='MERGED', merged_source='-- old unverified merge' WHERE task_id='L-test'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "MERGED");
    let task = repo
        .next_merge_task("")
        .await
        .unwrap()
        .expect("historical MERGED task must be queued for trusted preflight");
    // Historical candidates must pass the same frozen-graph check as active tasks.
    let mut stale = task.clone();
    stale.nodes[0].lease_epoch += 1;
    assert!(!repo.finish_merge(&stale, Err("stale graph")).await.unwrap());
    let expected = pm_service::verifier::assembly::assemble_task(&task).unwrap();
    let verifier = Arc::new(Verifier(
        Mutex::new(None),
        vec![completed(None, true)],
        AtomicUsize::new(0),
    ));
    ExternalVerifierBridge::new(repo.clone(), verifier.clone())
        .reconcile_merge(&mut String::new())
        .await
        .unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 1);
    assert!(repo.next_merge_task("").await.unwrap().is_none());
    let (status, source) = task_merge_state(&pool, "L-test").await;
    assert_eq!(status, "PREFLIGHT_PASSED");
    assert_eq!(source.as_deref(), Some(expected.source.as_str()));
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn oversized_merge_yields_to_next_task_and_retries_a_new_version_immediately() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    for statement in [
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,merge_version)
         VALUES ('A','Demo','True','[]','lean',1)",
        "INSERT INTO nodes(task_id,node_id,status,statement,imports,verified_body)
         VALUES ('A','root-A','VERIFIED','True','[]','by trivial')",
    ] {
        sqlx::query(statement).execute(pool.pool()).await.unwrap();
    }
    let stale = repo.next_merge_task("").await.unwrap().unwrap();
    assert_eq!(stale.task_id, "A");
    // No individual row exceeds the read budget. Only the whole graph does.
    for statement in [
        "UPDATE tasks SET merge_version=2 WHERE task_id='A'",
        "UPDATE nodes SET status='DECOMPOSED', glue_proof='by trivial' WHERE node_id='root-A'",
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,verified_helpers,verified_body)
         SELECT 'A','leaf-'||i,'root-A','VERIFIED','True','[]',repeat('x',1048576),'by trivial'
         FROM generate_series(1,17) i",
    ] {
        sqlx::query(statement).execute(pool.pool()).await.unwrap();
    }
    let verifier = Arc::new(Verifier(
        Mutex::new(None),
        vec![completed(None, true)],
        AtomicUsize::new(0),
    ));
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    let mut cursor = String::new();
    bridge.reconcile_merge(&mut cursor).await.unwrap();
    assert_eq!(cursor, "A");
    assert_eq!(verifier.2.load(Ordering::SeqCst), 0);
    assert!(!repo.finish_merge(&stale, Err("late")).await.unwrap());
    assert_eq!(task_merge_state(&pool, "A").await, ("ACTIVE".into(), None));
    let merge_mode: String = sqlx::query_scalar("SELECT merge_mode FROM tasks WHERE task_id='A'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(merge_mode, MERGE_MODE_MULTI_FILE);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM task_merge_retries")
            .fetch_one(pool.pool())
            .await
            .unwrap(),
        0
    );

    // A fresh replica also skips the promoted multi_file task on single-file
    // merge. The original cursor reaches L-test on the very next tick.
    assert_eq!(
        repo.next_merge_task("").await.unwrap().unwrap().task_id,
        "L-test"
    );
    bridge.reconcile_merge(&mut cursor).await.unwrap();
    assert_eq!(cursor, "L-test");
    assert_eq!(
        task_merge_state(&pool, "L-test").await.0,
        "PREFLIGHT_PASSED"
    );
    assert!(repo.next_merge_task("").await.unwrap().is_none());

    // Replan A back to single_file. Incomplete graphs are still excluded, and
    // pruned text does not count against the new generation's budget.
    for statement in [
        "UPDATE tasks SET merge_version=3, merge_mode='single_file', merged_manifest_json=NULL WHERE task_id='A'",
        "UPDATE nodes SET status='VERIFIED' WHERE node_id='root-A'",
        "UPDATE nodes SET status='OPEN' WHERE node_id='leaf-1'",
    ] {
        sqlx::query(statement).execute(pool.pool()).await.unwrap();
    }
    assert!(repo.next_merge_task("").await.unwrap().is_none());
    sqlx::query(
        "UPDATE nodes SET status='PRUNED' WHERE task_id='A' AND parent_node_id IS NOT NULL",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    bridge.reconcile_merge(&mut cursor).await.unwrap();
    assert_eq!(cursor, "A");
    assert_eq!(verifier.2.load(Ordering::SeqCst), 2);
    assert_eq!(task_merge_state(&pool, "A").await.0, "PREFLIGHT_PASSED");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM task_merge_retries")
            .fetch_one(pool.pool())
            .await
            .unwrap(),
        0
    );
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn merge_decode_failure_advances_cursor_and_preserves_the_verifier_attempt() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let task = repo.next_merge_task("").await.unwrap().unwrap();
    let module = pm_service::verifier::assembly::assemble_task(&task).unwrap();
    let generation = format!(
        "merge-{}-1-{}",
        task.nodes[0].seq,
        &module.content_sha256[..32]
    );
    repo.prepare_merge_retry(&task.task_id, &generation, 100.0)
        .await
        .unwrap();
    repo.schedule_merge_retry(&task.task_id, &generation, 1, 4, 101.0, 100.0)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET imports='[1]' WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    let verifier = Arc::new(Verifier::default());
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    let mut cursor = String::new();
    for _ in 0..2 {
        cursor.clear();
        assert!(bridge.reconcile_merge(&mut cursor).await.is_err());
        assert_eq!(cursor, "L-test");
        assert_eq!(verifier.2.load(Ordering::SeqCst), 0);
        assert!(repo.next_merge_task("").await.unwrap().is_none());
        let marker: String = sqlx::query_scalar(
            "UPDATE task_merge_retries SET retry_at=0 WHERE task_id='L-test' RETURNING generation",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(marker, format!("{generation}:load:1:decode"));
    }
    sqlx::query("UPDATE nodes SET imports='[]' WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    bridge.reconcile_merge(&mut cursor).await.unwrap();
    assert_eq!(
        verifier
            .0
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .request
            .request_id,
        format!("{generation}-4")
    );
    let restored: (String, i64, bool) = sqlx::query_as(
        "SELECT generation, attempt, retry_at>updated_at FROM task_merge_retries WHERE task_id='L-test'",
    ).fetch_one(pool.pool()).await.unwrap();
    assert_eq!(restored, (generation, 4, true));
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn stale_merge_failure_waiting_on_planner_reset_keeps_task_active() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    sqlx::query("UPDATE nodes SET status='DECOMPOSED', verified_body=NULL WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,verified_body)
         VALUES ('L-test','leaf','root','VERIFIED','True','[]','by trivial')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let task = repo.next_merge_task("").await.unwrap().unwrap();
    let mut planner = pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT 1 FROM tasks WHERE task_id='L-test' FOR UPDATE")
        .fetch_one(&mut *planner)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET status='OPEN', verified_body=NULL WHERE node_id='leaf'")
        .execute(&mut *planner)
        .await
        .unwrap();

    // Commit only once finish_merge is waiting on this transaction's task lock.
    let reset = async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks
                 WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *planner)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        planner.commit().await.unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(repo.finish_merge(&task, Err("oversized plan")), reset)
    })
    .await
    .expect("finish_merge did not reach the planner lock");
    assert!(!result.unwrap());
    let state: (String, i32, String) = sqlx::query_as(
        "SELECT t.status, t.merge_version, n.status FROM tasks t
         JOIN nodes n USING (task_id) WHERE n.node_id='leaf'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(state, ("ACTIVE".into(), task.merge_version, "OPEN".into()));
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn replan_during_merge_read_cannot_splice_graphs_or_defer_the_new_version() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    sqlx::query("UPDATE nodes SET imports='[1]' WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    // The selector only touches tasks, nodes and retries. Hold the first read
    // of node_edges (the size estimate) until version 2 is committed.
    let mut writer = pool.begin_read_write().await.unwrap();
    sqlx::query("LOCK TABLE node_edges IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *writer)
        .await
        .unwrap();
    let replan = async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks
                 WHERE relation='node_edges'::regclass AND NOT granted
                   AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *writer)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        for statement in [
            "UPDATE nodes SET imports='[]' WHERE node_id='root'",
            "UPDATE tasks SET merge_version=2 WHERE task_id='L-test'",
            "INSERT INTO task_merge_retries(task_id,generation,attempt,retry_at,updated_at)
             VALUES ('L-test','new-request',2,101,100)",
        ] {
            sqlx::query(statement).execute(&mut *writer).await.unwrap();
        }
        writer.commit().await.unwrap();
    };
    let repo = PgRepositories::new(pool.clone());
    let verifier = Arc::new(Verifier::default());
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    let mut cursor = String::new();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(bridge.reconcile_merge(&mut cursor), replan)
    })
    .await
    .expect("merge read did not reach the replan barrier");
    // The old snapshot must still see its malformed imports. Its late failure
    // cannot overwrite the retry state saved by the replan.
    assert!(matches!(result, Err(DomainError::Internal(_))));
    assert_eq!(cursor, "L-test");
    assert_eq!(verifier.2.load(Ordering::SeqCst), 0);
    let retry: (String, i64, f64) = sqlx::query_as(
        "SELECT generation,attempt,retry_at FROM task_merge_retries WHERE task_id='L-test'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(retry, ("new-request".into(), 2, 101.0));
    assert_eq!(
        repo.next_merge_task("")
            .await
            .unwrap()
            .unwrap()
            .merge_version,
        2
    );
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn assembled_source_over_2mib_auto_promotes_and_settles_via_multi_merge_service() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    // Replace default small task with a 3-node task (~2.2 MiB total, well under
    // the 16 MiB read budget but above the 2 MiB single-file verifier limit).
    sqlx::query("DELETE FROM nodes WHERE task_id = 'L-test'")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM tasks WHERE task_id = 'L-test'")
        .execute(pool.pool())
        .await
        .unwrap();
    let pad_body = format!("by\n  -- {}\n  trivial", "a".repeat(1_150_000));
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, allowed_imports, backend, merge_version)
         VALUES ('L-big', 'Demo.Big', 'theorem big_root : True', '[\"Init\"]', '[\"Init\"]', 'lean', 1)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, parent_node_id, status, statement, imports, glue_proof)
         VALUES ('L-big', 'big-root', NULL, 'DECOMPOSED', 'theorem big_root : True', '[\"Init\"]', 'by exact child_a')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    for child in ["child_a", "child_b"] {
        sqlx::query(
            "INSERT INTO nodes(task_id, node_id, parent_node_id, status, statement, imports, verified_body)
             VALUES ('L-big', $1, 'big-root', 'VERIFIED', 'True', '[\"Init\"]', $2)",
        )
        .bind(child)
        .bind(&pad_body)
        .execute(pool.pool())
        .await
        .unwrap();
    }

    // 1. Single-file merge sees > 2 MiB assembled source and auto-promotes to multi_file.
    let verifier = Arc::new(Verifier::default());
    let metrics = Arc::new(pm_service::metrics::LeanImportMetrics::default());
    let bridge = ExternalVerifierBridge::new(repo.clone(), verifier.clone())
        .with_import_metrics(metrics.clone());
    let mut cursor = String::new();
    bridge.reconcile_merge(&mut cursor).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 0);
    let (status, mode, merged_src, merge_err): (String, String, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT status, merge_mode, merged_source, merge_error FROM tasks WHERE task_id = 'L-big'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(status, "ACTIVE");
    assert_eq!(mode, MERGE_MODE_MULTI_FILE);
    assert!(merged_src.is_none());
    assert!(merge_err.is_none());
    assert!(repo.next_merge_task("").await.unwrap().is_none());

    // 2. MultiMergeService lists the promoted task and streams its export frames.
    let primary_key = "multi-merge-primary-key-0123456789abcdef";
    let fallback_key = "multi-merge-fallback-key-fedcba9876543210";
    let svc = MultiMergeService::new(
        Arc::new(repo.clone()),
        MultiMergeConfig {
            auth_token: "multi-merge-bearer-token-0123456789abcdef".into(),
            receipt_key: primary_key.into(),
            fallback_receipt_keys: vec![fallback_key.into()],
        },
    )
    .with_import_metrics(metrics.clone());
    let check_samples = |expected: u64| {
        let mut body = String::new();
        metrics.append_metrics(&mut body);
        assert!(body.contains(&format!(
            "proofmesh_rust_lean_imports_total{{path=\"multi_file\",profile=\"stdlib_only\"}} {expected}\n"
        )));
        assert!(body
            .lines()
            .filter(|line| line.contains("path=\"single_file\""))
            .all(|line| line.ends_with(" 0")));
    };
    let pending = svc.list_pending_tasks().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].task_id, "L-big");
    assert_eq!(pending[0].merge_version, 1);
    assert_eq!(pending[0].node_count, 3);

    let mut rx = svc.export_task_stream("L-big", Some(1)).await.unwrap();
    let mut header = None;
    let mut nodes = Vec::new();
    while let Some(frame) = rx.recv().await {
        match frame.unwrap() {
            MultiMergeExportFrame::Header(h) => header = Some(h),
            MultiMergeExportFrame::Node(n) => nodes.push(n),
        }
    }
    let header = header.expect("header frame");
    assert_eq!(nodes.len(), 3);

    // 3. Compute the exact deterministic manifest digest from the streamed frames.
    let plan = MultiFileTaskPlan::from_header(&header).unwrap();
    let topo: Vec<MultiMergeTopologyNode> = nodes
        .iter()
        .map(|n| MultiMergeTopologyNode {
            id: n.id.clone(),
            seq: n.seq,
            root: n.root,
            statement: n.statement.clone(),
            imports: n.imports.clone(),
            deps: n.deps.clone(),
            children: n.children.clone(),
            decomposed: n.decomposed,
            has_body: n.body.is_some(),
        })
        .collect();
    let validated = validate_and_order_topology(&topo, &header.frozen_statement).unwrap();
    let mut builder = MultiFileManifestBuilder::new(plan.clone());
    if let Some(shared) = render_shared_module(&plan).unwrap() {
        builder.push_auxiliary(&shared);
    }
    for node in &nodes {
        let rendered = render_node_module(&plan, node, &validated.seq_by_id).unwrap();
        builder.push_node(&node.id, node.seq, &rendered);
    }
    let root_file =
        render_root_module(&plan, validated.root_seq, &validated.root_statement).unwrap();
    builder.push_auxiliary(&root_file);
    let audit_file = render_audit_module(&plan).unwrap();
    builder.push_auxiliary(&audit_file);
    let summary = builder.finish();
    let manifest_sha256 = summary.manifest_sha256.clone();

    let base_receipt = MultiMergeReceiptPayload {
        schema_version: 1,
        task_id: "L-big".into(),
        merge_version: 1,
        module_name: "Demo.Big".into(),
        frozen_statement_sha256: plan.frozen_statement_sha256.clone(),
        manifest_sha256: manifest_sha256.clone(),
        node_count: summary.node_count,
        total_source_bytes: summary.total_source_bytes,
        outcome: "passed".into(),
        failure_class: None,
        axioms: vec!["propext".into()],
        toolchain: "leanprover/lean4:v4.36.0".into(),
        baseline_manifest_sha256: "c".repeat(64),
        worker_id: "xupt-lake-01".into(),
        elapsed_ms: 12_500,
        detail: None,
        artifact_uri: None,
    };

    // 4. Negative security checks before valid settle.
    let bad_mac =
        sign_multi_merge_receipt(&base_receipt, "wrong-key-0123456789abcdef0123456789").unwrap();
    assert!(matches!(
        svc.settle_task("L-big", bad_mac).await,
        Err(DomainError::Unauthorized(_))
    ));

    let mut tampered = base_receipt.clone();
    tampered.manifest_sha256 = "0".repeat(64);
    let tampered_signed = sign_multi_merge_receipt(&tampered, primary_key).unwrap();
    assert!(matches!(
        svc.settle_task("L-big", tampered_signed).await,
        Err(DomainError::Conflict(_))
    ));

    let mut stale_ver = base_receipt.clone();
    stale_ver.merge_version = 2;
    let stale_signed = sign_multi_merge_receipt(&stale_ver, primary_key).unwrap();
    assert!(matches!(
        svc.settle_task("L-big", stale_signed).await,
        Err(DomainError::Conflict(_))
    ));

    let mut bad_axiom = base_receipt.clone();
    bad_axiom.axioms = vec!["sorryAx".into()];
    let bad_axiom_signed = sign_multi_merge_receipt(&bad_axiom, primary_key).unwrap();
    assert!(matches!(
        svc.settle_task("L-big", bad_axiom_signed).await,
        Err(DomainError::BadRequest(_))
    ));

    let mut infra = base_receipt.clone();
    infra.outcome = "infra_fault".into();
    infra.failure_class = Some("timeout".into());
    infra.axioms.clear();
    let infra_signed = sign_multi_merge_receipt(&infra, primary_key).unwrap();
    let infra_resp = svc.settle_task("L-big", infra_signed).await.unwrap();
    assert!(!infra_resp.applied);
    assert_eq!(infra_resp.status, "ACTIVE");
    check_samples(0);

    // 5. Valid passed receipt (signed with fallback key to verify rotation) settles atomically.
    let valid_signed = sign_multi_merge_receipt(&base_receipt, fallback_key).unwrap();
    let settled = svc
        .settle_task("L-big", valid_signed.clone())
        .await
        .unwrap();
    assert!(settled.ok);
    assert!(settled.applied);
    assert_eq!(settled.status, "PREFLIGHT_PASSED");
    assert_eq!(settled.manifest_sha256, manifest_sha256);
    assert!(
        !svc.settle_task("L-big", valid_signed)
            .await
            .unwrap()
            .applied
    );
    check_samples(3);

    let (final_status, final_src, final_manifest): (String, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT status, merged_source, merged_manifest_json FROM tasks WHERE task_id = 'L-big'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(final_status, "PREFLIGHT_PASSED");
    assert!(final_src.is_none());
    let manifest_val: serde_json::Value =
        serde_json::from_str(final_manifest.as_deref().unwrap()).unwrap();
    assert_eq!(manifest_val["manifest_sha256"], manifest_sha256);
    assert_eq!(manifest_val["worker_id"], "xupt-lake-01");

    let audit_row: (String, i32, i32) = sqlx::query_as(
        "SELECT verifiable_fact, ok, compiler_checked FROM verifications WHERE node_id = 'big-root' LIMIT 1",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(audit_row.0.contains("xupt-lake-01"), "{}", audit_row.0);
    assert!(audit_row.0.contains(&manifest_sha256), "{}", audit_row.0);
    assert_eq!((audit_row.1, audit_row.2), (1, 1));
    assert!(svc.list_pending_tasks().await.unwrap().is_empty());

    // 6. Proof rejection on a multi_file task transitions it to MERGE_FAILED with merge_error.
    sqlx::query(
        "UPDATE tasks SET status='ACTIVE', merge_version=2, merged_manifest_json=NULL, merge_error=NULL WHERE task_id='L-big'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let mut header_v2 = header.clone();
    header_v2.merge_version = 2;
    let plan_v2 = MultiFileTaskPlan::from_header(&header_v2).unwrap();
    let mut builder_v2 = MultiFileManifestBuilder::new(plan_v2.clone());
    if let Some(shared) = render_shared_module(&plan_v2).unwrap() {
        builder_v2.push_auxiliary(&shared);
    }
    for node in &nodes {
        let rendered = render_node_module(&plan_v2, node, &validated.seq_by_id).unwrap();
        builder_v2.push_node(&node.id, node.seq, &rendered);
    }
    builder_v2.push_auxiliary(
        &render_root_module(&plan_v2, validated.root_seq, &validated.root_statement).unwrap(),
    );
    builder_v2.push_auxiliary(&render_audit_module(&plan_v2).unwrap());
    let summary_v2 = builder_v2.finish();

    let mut rejected = base_receipt;
    rejected.merge_version = 2;
    rejected.manifest_sha256 = summary_v2.manifest_sha256;
    rejected.outcome = "failed".into();
    rejected.failure_class = Some("proof_rejected".into());
    rejected.axioms.clear();
    rejected.detail = Some("audit kernel check rejected".into());
    let rej_signed = sign_multi_merge_receipt(&rejected, primary_key).unwrap();
    let rej_resp = svc.settle_task("L-big", rej_signed).await.unwrap();
    assert!(rej_resp.applied);
    assert_eq!(rej_resp.status, "MERGE_FAILED");
    check_samples(6);
    let err_text: Option<String> =
        sqlx::query_scalar("SELECT merge_error FROM tasks WHERE task_id = 'L-big'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert!(err_text
        .as_deref()
        .unwrap_or("")
        .contains("audit kernel check rejected"));

    // Sanity check unused import constant.
    assert_eq!(MERGE_MODE_SINGLE_FILE, "single_file");

    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn closure_requires_current_counted_evidence_and_fences_replacement() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let insert = "INSERT INTO verifications(node_id,lease_epoch,tier,backend,ok,guard_ok,duration_ms,lean_error_digest,verifiable_fact,compiler_checked,counts_toward_job_outcome)
        SELECT node_id,lease_epoch+$1,$2,'lean',1,1,0,'','synthetic',1,$3 FROM nodes WHERE node_id='root' RETURNING run_id";
    for (delta, tier, counted) in [
        (1, "L1", 1),
        (0, "DRAFT", 1),
        (0, "FULL", 1),
        (0, "GLUE", 1),
        (0, "L1", 0),
    ] {
        sqlx::query(insert)
            .bind(delta)
            .bind(tier)
            .bind(counted)
            .execute(pool.pool())
            .await
            .unwrap();
    }
    let missing = repo.next_merge_task("").await.unwrap().unwrap();
    assert_eq!(missing.nodes[0].verification_run, None);
    assert!(pm_service::verifier::assembly::assemble_closure(
        &missing, "lean436", "manifest", "revision"
    )
    .is_err());
    let mut previous = missing;
    for _ in 0..2 {
        let run: i64 = sqlx::query_scalar(insert)
            .bind(0)
            .bind("L1")
            .bind(1)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        let current = repo.next_merge_task("").await.unwrap().unwrap();
        assert_eq!(current.nodes[0].verification_run, Some(run));
        assert!(!repo
            .finish_merge(&previous, Ok(("old", "expired")))
            .await
            .unwrap());
        assert!(!repo.finish_merge(&previous, Err("expired")).await.unwrap());
        previous = current;
    }
    // Fail after the task update and retry deletion, then replay the same
    // frozen result. Neither side effect may survive the failed FULL insert.
    repo.prepare_merge_retry("L-test", "frozen", 1.0)
        .await
        .unwrap();
    sqlx::query(
        "ALTER TABLE verifications ADD CONSTRAINT block_full CHECK (tier <> 'FULL') NOT VALID",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let failure = repo
        .finish_merge(&previous, Ok(("current", "synthetic")))
        .await
        .unwrap_err();
    assert!(matches!(failure, pm_data::DataError::Query(_)));
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "ACTIVE");
    let retry: String =
        sqlx::query_scalar("SELECT generation FROM task_merge_retries WHERE task_id='L-test'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(retry, "frozen");
    sqlx::query("ALTER TABLE verifications DROP CONSTRAINT block_full")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(repo
        .finish_merge(&previous, Ok(("current", "synthetic")))
        .await
        .unwrap());
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}
