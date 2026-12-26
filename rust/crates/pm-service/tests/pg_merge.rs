//! Recover a completed proof tree after restart and verify merge reconciliation.
use async_trait::async_trait;
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::DomainError;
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
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 1);
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "ACTIVE");
    tokio::time::sleep(Duration::from_secs(1)).await;
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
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
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 1);
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "ACTIVE");
    tokio::time::sleep(Duration::from_secs(1)).await;
    bridge.reconcile_merge(&mut String::new()).await.unwrap();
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
    let (generation, delay): (String, f64) = sqlx::query_as(
        "SELECT generation, retry_at-updated_at FROM task_merge_retries WHERE task_id='A'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(generation, ":load:2:budget");
    assert_eq!(delay, 60.0);

    // A fresh replica also skips this version. The original cursor reaches B
    // on the very next tick without waiting for the deferral to expire.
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

    // Replan A. Incomplete graphs are still excluded, and pruned text does
    // not count against the new generation's budget.
    for statement in [
        "UPDATE tasks SET merge_version=3 WHERE task_id='A'",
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
