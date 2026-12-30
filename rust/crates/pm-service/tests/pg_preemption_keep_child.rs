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

// Queue both transactions on the same row before releasing it, in a known order.
async fn wait_for_waiter(db: &mut sqlx::PgConnection, blocker: Option<i32>) -> i32 {
    loop {
        let pid = sqlx::query_scalar(
            "SELECT pid FROM pg_locks WHERE NOT granted
             AND COALESCE($1, pg_backend_pid()) = ANY(pg_blocking_pids(pid))",
        )
        .bind(blocker)
        .fetch_optional(&mut *db)
        .await
        .unwrap();
        if let Some(pid) = pid {
            return pid;
        }
        tokio::task::yield_now().await;
    }
}

async fn race<A: Future, B: Future>(
    pool: &PgPoolHandle,
    first: A,
    second: B,
) -> (A::Output, B::Output) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut lock = pool.begin_read_write().await.unwrap();
        sqlx::query("SELECT 1 FROM nodes WHERE node_id='root' FOR UPDATE")
            .execute(&mut *lock)
            .await
            .unwrap();
        tokio::join!(first, async {
            let pid = wait_for_waiter(&mut lock, None).await;
            let (result, ()) = tokio::join!(second, async {
                wait_for_waiter(&mut lock, Some(pid)).await;
                lock.commit().await.unwrap();
            });
            result
        })
    })
    .await
    .expect("preemption and decomposition must serialize without deadlock")
}

#[tokio::test]
async fn request_and_keep_serialize_without_moving_the_parent_request() {
    for request_first in [true, false] {
        let Some(f) = Fixture::new().await else {
            return;
        };
        let req = request("root", REQUEST);
        let split = refinement(REQUEST);
        let pending = f.repo.request_preemption(&req, &|_| false);
        let commit = f.repo.commit_decomposition(&split);
        let (requested, kept) = if request_first {
            race(&f.pool, pending, commit).await
        } else {
            let (kept, requested) = race(&f.pool, commit, pending).await;
            (requested, kept)
        };
        assert_eq!(kept.unwrap().kept_claim.unwrap().node_id, "child");
        if request_first {
            assert_eq!(requested.unwrap().status, "PENDING");
            f.assert_request("PENDING").await;
            let err = f
                .repo
                .execute_preemption(&claim("root", "Bob", TRANSFER), &|_| false)
                .await
                .unwrap_err();
            assert!(matches!(err, DataError::Conflict(msg) if msg.contains("DECOMPOSED")));
            f.assert_request("INVALIDATED").await;
        } else {
            assert!(
                matches!(requested, Err(DataError::Conflict(msg)) if msg.contains("DECOMPOSED"))
            );
        }
        f.assert_kept("child", "Ada:1", Some(START)).await;
        // A new request is eligible immediately, with its own grace period.
        let child = f
            .repo
            .request_preemption(&request("child", TRANSFER), &|_| false)
            .await
            .unwrap();
        assert_eq!(child.grace_until, TRANSFER + 100.);
        f.finish().await;
    }
}

#[tokio::test]
async fn transfer_and_verifier_settlement_have_exactly_one_winner() {
    for transfer_first in [true, false] {
        let Some(f) = Fixture::new().await else {
            return;
        };
        f.request_parent().await;
        let split = refinement(TRANSFER);
        let job = f
            .repo
            .reserve_external_job(&CreateExternalVerificationJobRequest {
                job_id: format!("vj_{:032x}", 1),
                operation: split.operation.clone(),
                node_id: "root".into(),
                task_id: "t".into(),
                node_version: 1,
                lease_epoch: 1,
                agent_id: "Ada:1".into(),
                member_id: "Ada".into(),
                authenticated_member: Some("Ada".into()),
                instance_session: None,
                submission_id: "split".into(),
                explicit_submission: true,
                request_digest: split.request_digest.clone().unwrap(),
                payload_json: serde_json::to_string(&split).unwrap(),
                verifier_target: "trusted".into(),
                verifier_request_id: "pending-split".into(),
                verifier_request_json: "{}".into(),
                lease_ttl_seconds: 1800.,
                now: REQUEST + 1.,
            })
            .await
            .unwrap()
            .record;
        let bob = claim("root", "Bob", TRANSFER);
        let transfer = f.repo.execute_preemption(&bob, &|_| false);
        let settle =
            f.repo
                .commit_decomposition_and_complete_job(&split, &job.job_id, "{}", None, TRANSFER);
        let (moved, settled) = if transfer_first {
            race(&f.pool, transfer, settle).await
        } else {
            let (settled, moved) = race(&f.pool, settle, transfer).await;
            (moved, settled)
        };
        let job = settled.unwrap();
        assert!(!job.pending);
        let result: Value = serde_json::from_str(job.result_json.as_deref().unwrap()).unwrap();
        assert_eq!(result["ok"], !transfer_first, "{result}");
        let active: Vec<(String, String, i32)> = sqlx::query_as(
            "SELECT node_id, claimed_by, lease_epoch FROM nodes WHERE status='LEASED'",
        )
        .fetch_all(f.pool.pool())
        .await
        .unwrap();
        if transfer_first {
            assert_eq!(moved.unwrap().new_lease_epoch, Some(2));
            assert_eq!(result["execution_class"], "LEASE_CONFLICT");
            f.assert_request("EXECUTED").await;
            assert_eq!(active, [("root".into(), "Bob:1".into(), 2)]);
            let clean: bool = sqlx::query_scalar(
                "SELECT NOT EXISTS (SELECT 1 FROM nodes WHERE node_id='child')
                 AND NOT EXISTS (SELECT 1 FROM submission_receipts)
                 AND NOT EXISTS (SELECT 1 FROM contribution_sessions WHERE node_id='child')",
            )
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
            assert!(clean);
        } else {
            assert!(matches!(moved, Err(DataError::Conflict(msg)) if msg.contains("DECOMPOSED")));
            f.assert_request("INVALIDATED").await;
            assert_eq!(active, [("child".into(), "Ada:1".into(), 1)]);
            f.assert_kept("child", "Ada:1", Some(START)).await;
        }
        f.finish().await;
    }
}

// Only the external verdicts are simulated. The bridge selects and inlines
// "easy", assembles the remaining obligation and settles the job in PostgreSQL.
struct Verifier;

#[async_trait]
impl ExternalVerifierApi for Verifier {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "lean436"))
    }

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        Ok(payload.request.request_id.clone())
    }

    async fn enqueue_trusted_request(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        unreachable!("only Lean jobs are expected")
    }

    async fn poll_trusted_status(
        &self,
        req: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        if req.capability == "lean4:l1-draft" {
            return Ok(TrustedJobStatus::DraftCompleted {
                outcome: if req.work_id == "easy" {
                    "passed"
                } else {
                    "failed"
                }
                .into(),
                failure_class: None,
                detail: None,
                worker_id: None,
                peak_rss_mb: None,
            });
        }
        Ok(TrustedJobStatus::Completed {
            outcome: "passed".into(),
            verified: true,
            trusted: true,
            failure_class: None,
            receipt_json: json!({}),
        })
    }
}

async fn decompose(repo: &PgRepositories, mut args: Value, now: f64) -> CommitDecompositionOutcome {
    let bridge = ExternalVerifierBridge::new(repo.clone(), Arc::new(Verifier));
    let mut config = McpConfig::default().with_external_verifier(Arc::new(bridge));
    config.native_decomposition = true;
    let service = McpService::new(repo.clone(), config);
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("Ada".into()),
        primary_role: Some("prover".into()),
        roles: ["prover".into()].into(),
        ..Default::default()
    });
    args["node_id"] = json!("root");
    args["agent_id"] = json!("Ada:1");
    args["lease_epoch"] = json!(1);
    args["submission_id"] = json!("split");
    let call = json!({
        "jsonrpc":"2.0", "id":1, "method":"tools/call",
        "params":{"name":"decompose_node", "arguments":args}
    });
    let McpOutcome::Reply(reply) = service.dispatch(&session, &call, now).await else {
        panic!("expected MCP reply")
    };
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn draft_auto_close_clears_absorbed_keep_or_preserves_the_survivors_clock() {
    for keep in ["easy", "child"] {
        let Some(f) = Fixture::new().await else {
            return;
        };
        f.request_parent().await;
        let args = json!({
            "mode":"refinement", "glue_proof":"by decide", "keep_child_id":keep,
            "child_specs":[
                {"node_id":"easy","statement":"True ∧ True"},
                {"node_id":"child","statement":"∀ a b : Nat, a * b = b * a"}
            ]
        });
        let result = decompose(&f.repo, args, REQUEST + 1.).await;
        assert_eq!(result.children.len(), 1);
        assert_eq!(result.children[0].node_id, "child");
        let (absent, sessions, receipt): (bool, i64, Option<String>) = sqlx::query_as(
            "SELECT NOT EXISTS (SELECT 1 FROM nodes WHERE node_id='easy'),
                    (SELECT count(*) FROM contribution_sessions WHERE node_id <> 'root'),
                    kept_node_id FROM submission_receipts WHERE node_id='root'",
        )
        .fetch_one(f.pool.pool())
        .await
        .unwrap();
        assert!(absent);
        if keep == "easy" {
            assert!(result.kept_claim.is_none());
            assert_eq!((sessions, receipt), (0, None));
            let open: bool = sqlx::query_scalar(
                "SELECT status='OPEN' AND claimed_by IS NULL AND lease_started_at IS NULL
                 AND lease_epoch=0 FROM nodes WHERE node_id='child'",
            )
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
            assert!(open);
        } else {
            assert_eq!(result.kept_claim.unwrap().node_id, "child");
            assert_eq!((sessions, receipt), (1, Some("child".into())));
            f.assert_kept("child", "Ada:1", Some(START)).await;
        }
        f.assert_request("PENDING").await;
        f.finish().await;
    }
}

#[tokio::test]
async fn multiple_unresolved_obligations_start_a_fresh_hold() {
    for new_sibling in [true, false] {
        let Some(f) = Fixture::new().await else {
            return;
        };
        f.request_parent().await;
        let mut split = refinement(REQUEST + 1.);
        if new_sibling {
            split.shared_child_ids.clear();
            split.children.push(ChildNodeSpec {
                node_id: "other".into(),
                statement: "3 < 4".into(),
                difficulty: "normal".into(),
                ..Default::default()
            });
        } else {
            sqlx::query("UPDATE nodes SET status='OPEN' WHERE node_id='shared'")
                .execute(f.pool.pool())
                .await
                .unwrap();
        }
        f.repo.commit_decomposition(&split).await.unwrap();
        f.assert_kept("child", "Ada:1", None).await;
        let err = f
            .repo
            .request_preemption(&request("child", TRANSFER), &|_| false)
            .await
            .unwrap_err();
        assert!(matches!(err, DataError::Conflict(msg) if msg.contains("threshold")));
        f.finish().await;
    }
}

#[tokio::test]
async fn unmet_dependency_rolls_back_refinement_but_skeleton_can_open() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    f.request_parent().await;
    sqlx::raw_sql(
        r#"INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t','dep','OPEN','4 < 5','[]');
           UPDATE nodes SET depends_on='["dep"]' WHERE node_id='root'"#,
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    let mut split = refinement(REQUEST + 1.);
    split.children[0].depends_on.push("dep".into());
    let err = f.repo.commit_decomposition(&split).await.unwrap_err();
    assert!(
        matches!(err, DataError::Conflict(msg) if msg.contains("DEPENDENCIES_NOT_READY") && msg.contains("refinement rolled back"))
    );
    let unchanged: bool = sqlx::query_scalar(
        "SELECT status='LEASED' AND claimed_by='Ada:1' AND lease_started_at=$1
           AND NOT EXISTS (SELECT 1 FROM nodes WHERE node_id='child')
           AND NOT EXISTS (SELECT 1 FROM submission_receipts)
         FROM nodes WHERE node_id='root'",
    )
    .bind(START)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert!(unchanged);
    f.assert_request("PENDING").await;

    split.operation = "submit_skeleton".into();
    split.shared_child_ids.clear();
    split.children[0].hole_name = Some("h".into());
    split.keep_fallback = "open".into();
    let result = f.repo.commit_decomposition(&split).await.unwrap();
    assert!(result.kept_claim.is_none());
    assert_eq!(result.keep_status.as_deref(), Some("OPEN"));
    assert_eq!(
        result.keep_reason.as_deref(),
        Some("DEPENDENCIES_NOT_READY")
    );
    let open: bool = sqlx::query_scalar(
        "SELECT status='OPEN' AND claimed_by IS NULL AND lease_started_at IS NULL
           AND lease_expires_at IS NULL AND lease_epoch=0
           AND NOT EXISTS (SELECT 1 FROM contribution_sessions WHERE node_id='child')
           AND EXISTS (SELECT 1 FROM submission_receipts WHERE kept_node_id IS NULL AND kept_epoch IS NULL)
         FROM nodes WHERE node_id='child'",
    ).fetch_one(f.pool.pool()).await.unwrap();
    assert!(open);
    f.finish().await;
}

#[tokio::test]
async fn expired_or_stale_parent_request_cannot_displace_the_current_holder() {
    for changed in [false, true] {
        let Some(f) = Fixture::new().await else {
            return;
        };
        f.request_parent().await;
        let now = if changed { TRANSFER } else { TRANSFER + 101. };
        let mut split = refinement(now + 1.);
        let mut start = START;
        if changed {
            f.repo
                .save_checkpoint(&SaveCheckpointRequest {
                    node_id: "root".into(),
                    member_key: "Ada".into(),
                    agent_id: "Ada:1".into(),
                    lease_epoch: Some(1),
                    now: REQUEST + 1.,
                    release: true,
                    ..Default::default()
                })
                .await
                .unwrap();
            start = REQUEST + 2.;
            let next = claim("root", "Cara", start);
            let lease = f.repo.claim_node(&next, &|_| false).await.unwrap();
            assert!(lease.lease_epoch > 1);
            split.lease_epoch = Some(lease.lease_epoch);
            split.agent_id = next.agent_id;
            split.member_key = next.member_key;
        }
        let err = f
            .repo
            .execute_preemption(&claim("root", "Bob", now), &|_| false)
            .await
            .unwrap_err();
        assert!(matches!(err, DataError::Conflict(_)));
        f.assert_request(if changed { "INVALIDATED" } else { "EXPIRED" })
            .await;
        f.repo.commit_decomposition(&split).await.unwrap();
        f.assert_kept("child", &split.agent_id, Some(start)).await;
        f.finish().await;
    }
}

#[tokio::test]
async fn replay_preserves_the_single_kept_lease_and_its_clock() {
    for legacy in [false, true] {
        let Some(f) = Fixture::new().await else {
            return;
        };
        if legacy {
            sqlx::query("UPDATE nodes SET lease_started_at=NULL WHERE node_id='root'")
                .execute(f.pool.pool())
                .await
                .unwrap();
        } else {
            f.request_parent().await;
        }
        let args = json!({
            "mode":"skeleton", "keep_hole":"h",
            "skeleton_proof":"by\n  have h : (4 = 2 + 2) ∧ True := by sorry\n  exact h.1.symm"
        });
        let first = decompose(&f.repo, args.clone(), REQUEST + 1.).await;
        assert!(!first.replayed);
        let kept = first.kept_claim.unwrap();
        assert_eq!(kept.lease_epoch, 1);
        let inherited = (!legacy).then_some(START);
        f.assert_kept(&kept.node_id, "Ada:1", inherited).await;
        let replay = decompose(&f.repo, args, TRANSFER).await;
        assert!(replay.replayed);
        assert_eq!(replay.kept_claim, Some(kept.clone()));
        f.assert_kept(&kept.node_id, "Ada:1", inherited).await;
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM nodes WHERE parent_node_id='root'),
                    (SELECT count(*) FROM contribution_sessions WHERE node_id=$1),
                    (SELECT count(*) FROM submission_receipts WHERE kept_node_id=$1 AND kept_epoch=1)",
        ).bind(&kept.node_id).fetch_one(f.pool.pool()).await.unwrap();
        assert_eq!(counts, (1, 1, 1));
        f.finish().await;
    }
}
