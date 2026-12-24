//! Recover a completed proof tree after restart, through the real gateway projection.
use async_trait::async_trait;
use pm_data::{GoldbachReadRepository, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::DomainError;
use pm_service::verifier::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 1);
    assert_eq!(
        repo.goldbach_task_snapshot("L-test")
            .await
            .unwrap()
            .unwrap()
            .status,
        "ACTIVE"
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 2);
    assert_eq!(
        repo.goldbach_task_snapshot("L-test")
            .await
            .unwrap()
            .unwrap()
            .status,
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
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 1);
    assert_eq!(
        repo.goldbach_task_snapshot("L-test")
            .await
            .unwrap()
            .unwrap()
            .status,
        "ACTIVE"
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 2);
    assert_eq!(
        repo.goldbach_task_snapshot("L-test")
            .await
            .unwrap()
            .unwrap()
            .status,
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
        let snapshot = repo
            .goldbach_task_snapshot("L-test")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.status, "ACTIVE");
        assert!(snapshot.source.is_none());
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
    assert_eq!(
        repo.goldbach_task_snapshot("L-test")
            .await
            .unwrap()
            .unwrap()
            .status,
        "PREFLIGHT_PASSED"
    );
    assert!(repo.goldbach_candidates().await.unwrap()[0].preflight_passed);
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
    assert_eq!(
        repo.goldbach_task_snapshot("L-test")
            .await
            .unwrap()
            .unwrap()
            .status,
        "MERGE_FAILED"
    );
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
    assert_eq!(
        repo.goldbach_task_snapshot("L-test")
            .await
            .unwrap()
            .unwrap()
            .status,
        "ACTIVE"
    );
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
    assert!(repo
        .goldbach_task_snapshot("L-test")
        .await
        .unwrap()
        .unwrap()
        .source
        .is_none());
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
    bridge().reconcile_merge(&mut String::new()).await.unwrap();
    assert!(!repo.finish_merge(&current, Err("late")).await.unwrap());
    assert!(repo.next_merge_task("").await.unwrap().is_none());
    assert!(repo.goldbach_candidates().await.unwrap()[0].preflight_passed);
    let snapshot = repo
        .goldbach_task_snapshot("L-test")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.status, "PREFLIGHT_PASSED");
    assert_eq!(snapshot.source.as_ref(), Some(&payload.source));
    assert!(snapshot.source_for_format("kproof", true).is_none());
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
        repo.goldbach_task_snapshot("L-test")
            .await
            .unwrap()
            .unwrap()
            .status,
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
#[cfg(feature = "closure-e2e")]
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
            worker_id: "l1-test".into(),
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
    wait_for_preflight(&bridge, &repo, &pool, "L-test").await;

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
    wait_for_preflight(&bridge, &repo, &pool, "D-test").await;

    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[cfg(feature = "closure-e2e")]
async fn wait_for_preflight(
    bridge: &ExternalVerifierBridge<PgRepositories>,
    repo: &PgRepositories,
    pool: &PgPoolHandle,
    task_id: &str,
) {
    let mut cursor = String::new();
    for _ in 0..100 {
        bridge.reconcile_merge(&mut cursor).await.unwrap();
        let state = repo.goldbach_task_snapshot(task_id).await.unwrap().unwrap();
        if state.status != "ACTIVE" {
            assert_eq!(state.status, "PREFLIGHT_PASSED", "task {task_id}");
            assert!(
                state.source.is_some(),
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
    assert_eq!(
        repo.goldbach_task_snapshot("L-test")
            .await
            .unwrap()
            .unwrap()
            .status,
        "ACTIVE"
    );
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
    assert!(!repo.goldbach_candidates().await.unwrap()[0].preflight_passed);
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
    assert!(repo.goldbach_candidates().await.unwrap()[0].preflight_passed);
    let snapshot = repo
        .goldbach_task_snapshot("L-test")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.status, "PREFLIGHT_PASSED");
    assert_eq!(snapshot.source.as_deref(), Some(expected.source.as_str()));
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
