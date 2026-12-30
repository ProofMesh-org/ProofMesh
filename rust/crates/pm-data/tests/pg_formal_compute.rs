//! PG16: real claim, reservation, PAT locks, durable decisions and settlement.
//! The service's receipt authentication is tested separately.
#[path = "common/test_schema.rs"]
mod test_schema;

use pm_data::{
    AccountAdminRepository, DataError, ExternalVerifierRepository, FormalComputeRepository,
    NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories,
};
use pm_domain::{
    ClaimNodeRequest, CommitVerifiedProofRequest, CreateExternalVerificationJobRequest,
    FormalDecisionRequest, FormalPermit, FormalPermitRequest,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

fn hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

struct Fixture {
    pool: PgPoolHandle,
    repo: PgRepositories,
    schema: String,
    dsn: String,
    pat: FormalPermitRequest,
}

impl Fixture {
    async fn new() -> Option<Self> {
        let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
            assert_ne!(
                std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
                Ok("1")
            );
            return None;
        };
        let schema = test_schema::create_and_migrate(&dsn, "formal").await;
        let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
            .await
            .unwrap();
        let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
        let pat = FormalPermitRequest {
            center_id: "center".into(),
            member_id: "miner".into(),
            token_hash: "a".repeat(64),
            scope: "b".repeat(64),
            worker_id: "draft-aaaaaaaaaaaa".into(),
        };
        sqlx::query(
            r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
              VALUES(1,'Miner','Miner','["draft_verifier","prover"]',1.0)"#,
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO member_tokens
                (token_id,token_hash,token_hint,member_id,role,roles,created_at)
              VALUES ('pat',$1,'fixture','Miner','draft_verifier','["draft_verifier"]',1.0)"#,
        )
        .bind(&pat.token_hash)
        .execute(pool.pool())
        .await
        .unwrap();
        Some(Self {
            pool,
            repo,
            schema,
            dsn,
            pat,
        })
    }

    async fn close(self) {
        self.pool.close().await;
        test_schema::drop(&self.dsn, &self.schema).await;
    }

    async fn permit(&self) -> FormalPermit {
        self.repo.formal_permit(&self.pat).await.unwrap().unwrap()
    }

    async fn job(&self, n: i32, permit: &FormalPermit) -> Job {
        let task = format!("t{n}");
        let node = format!("n{n}");
        let member = format!("submit{n}");
        let agent_id = format!("{member}:1");
        let id = format!("vj_{n:032x}");
        let now: f64 = sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::float8")
            .fetch_one(self.pool.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,allowed_imports,backend,status)
             VALUES ($1,'Formal.Test','theorem root : True','[]','[]','lean','ACTIVE')"
        ).bind(&task).execute(self.pool.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO nodes(task_id,node_id,statement,imports,difficulty,status)
             VALUES ($1,$2,'theorem root : True','[]','normal','OPEN')",
        )
        .bind(&task)
        .bind(&node)
        .execute(self.pool.pool())
        .await
        .unwrap();
        let lease = self
            .repo
            .claim_node(
                &ClaimNodeRequest {
                    node_id: node.clone(),
                    agent_id: agent_id.clone(),
                    member_key: member.clone(),
                    model_id: "test-model".into(),
                    model_family: "test".into(),
                    harness: "cli".into(),
                    harness_version: "1".into(),
                    lease_ttl_seconds: 600.,
                    initial_activity_ttl_seconds: 600.,
                    now,
                    ..Default::default()
                },
                &|_| false,
            )
            .await
            .unwrap();
        let key = hash("fixture");
        let request_id = format!(
            "pmformal-{}",
            hash(&format!("pmev-formal-v1\n{id}\nsigner\n{key}"))
        );
        let mut envelope = json!({
            "request_id":request_id,"delivery_id":id,"schema_version":1,
            "project_id":task,"bench_id":"lean4","manifest_version":"1","work_id":node,
            "work_version":1,"capability":"lean4:l1","environment_id":"env","content_sha256":hash("proof"),
        });
        envelope.sort_all_objects();
        let req = CreateExternalVerificationJobRequest {
            operation: "submit_proof".into(),
            node_id: node.clone(),
            task_id: task,
            agent_id: agent_id.clone(),
            member_id: member.clone(),
            authenticated_member: Some(member.clone()),
            job_id: id.clone(),
            lease_epoch: lease.lease_epoch,
            node_version: lease.version,
            submission_id: "sub".into(),
            request_digest: hash("sub"),
            explicit_submission: true,
            payload_json: json!({"proof_body":"by trivial","helpers":"","imports":[],
                "formal_compute":{"center_id":"center","worker_id":"signer","key_sha256":key}})
            .to_string(),
            verifier_channel: "pmev".into(),
            payload_meta: Some(json!({"router_notifications":true})),
            verifier_target: "trusted".into(),
            verifier_request_id: format!("pending-{n:032x}"),
            verifier_request_json: envelope.to_string(),
            lease_ttl_seconds: 600.,
            now,
            ..Default::default()
        };
        assert!(self.repo.reserve_external_job(&req).await.unwrap().inserted);
        let proof = CommitVerifiedProofRequest {
            node_id: node,
            agent_id,
            member_key: member,
            expected_version: lease.version,
            lease_epoch: lease.lease_epoch,
            submission_id: Some("sub".into()),
            request_digest: Some(hash("sub")),
            proof_body: "by trivial".into(),
            helpers: String::new(),
            imports: vec![],
            input_tokens: 1,
            output_tokens: 2,
            total_tokens: 3,
            now,
        };
        let execution = FormalDecisionRequest {
            center_id: "center".into(),
            executor_allowed: true,
            request_id,
            request_sha256: hash(&envelope.to_string()),
            worker_id: permit.worker_id.clone(),
            member_id: "MINER".into(),
            scope: permit.scope.clone(),
            permit_id: Some(permit.permit_id.clone()),
            generation: permit.generation,
            lease_id: "lease-0000000000000001".into(),
            lease_epoch: 55,
            attempt: 1,
            certificate_sha256: Some(hash("certificate")),
            passed: true,
        };
        Job {
            id,
            envelope,
            proof,
            execution,
        }
    }
}

struct Job {
    id: String,
    envelope: Value,
    proof: CommitVerifiedProofRequest,
    execution: FormalDecisionRequest,
}

impl Job {
    async fn ack(&self, repo: &PgRepositories) {
        repo.attach_external_job_request(
            &self.id,
            &self.execution.request_id,
            &self.envelope.to_string(),
            self.proof.now,
        )
        .await
        .unwrap()
        .unwrap();
    }

    fn receipt(&self, decision_id: &str) -> Value {
        let mut receipt = self.envelope.clone();
        let r = &self.execution;
        receipt["worker_id"] = json!("signer");
        receipt["epoch"] = json!(r.lease_epoch);
        receipt["attempt"] = json!(r.attempt);
        receipt["lease_id"] = json!(r.lease_id);
        receipt["trusted"] = json!(true);
        receipt["detail"] = json!(format!("pmev-decision-v1 {decision_id}"));
        receipt["outcome"] = json!(if r.passed { "passed" } else { "failed" });
        receipt["failure_class"] = if r.passed {
            Value::Null
        } else {
            json!("proof_rejected")
        };
        receipt
    }

    async fn commit(
        &self,
        repo: &PgRepositories,
        receipt: Option<&Value>,
    ) -> Result<(), DataError> {
        let result = repo
            .commit_verified_proof_with_decision(
                &self.proof,
                &self.id,
                "sub",
                Some("signer"),
                receipt,
                self.proof.now,
            )
            .await?;
        assert!(!result.pending);
        Ok(())
    }
}

async fn wait_for_waiter(db: &sqlx::PgPool, holder_pid: i32) -> i32 {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if let Some(pid) = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
            )
            .bind(holder_pid)
            .fetch_optional(db)
            .await
            .unwrap()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected a real lock wait")
}

#[tokio::test]
async fn decision_first_then_revocation_and_lost_ack() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let (a, b) = tokio::join!(f.permit(), f.permit());
    assert_eq!(a, b);
    let job = f.job(1, &a).await;
    let repo = &f.repo;
    let db = f.pool.pool();
    let mut holder = db.begin().await.unwrap();
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM external_verification_jobs FOR UPDATE")
            .fetch_one(&mut *holder)
            .await
            .unwrap();
    let (decision, _, _) = tokio::join!(
        repo.formal_decide(&job.execution),
        async {
            let deciding = wait_for_waiter(db, pid).await;
            wait_for_waiter(db, deciding).await;
            holder.commit().await.unwrap();
        },
        async {
            wait_for_waiter(db, pid).await;
            repo.revoke_own_member_token("mInEr", "pat", job.proof.now)
                .await
                .unwrap();
        },
    );
    let decision = decision.unwrap().unwrap();
    assert!(decision.approved && !decision.retired);
    let mut changed_config = job.execution.clone();
    changed_config.executor_allowed = false;
    assert_eq!(
        repo.formal_decide(&changed_config).await.unwrap(),
        Some(decision.clone())
    );
    assert!(repo.formal_permit(&f.pat).await.unwrap().is_none());
    assert_eq!(
        repo.formal_decide(&job.execution).await.unwrap(),
        Some(decision.clone())
    );
    let mut different = job.execution.clone();
    different.attempt += 1;
    assert!(matches!(
        repo.formal_decide(&different).await,
        Err(DataError::Conflict(_))
    ));
    different.lease_id = "lease-0000000000000002".into();
    assert!(matches!(
        repo.formal_decide(&different).await,
        Err(DataError::Conflict(_))
    ));
    assert!(repo
        .attach_external_job_request(
            &job.id,
            "pmjob-wrong",
            &job.envelope.to_string(),
            job.proof.now
        )
        .await
        .unwrap()
        .is_none());
    repo.abort_reserved_external_job(&job.id, &job.proof.node_id, job.proof.lease_epoch)
        .await
        .unwrap();
    job.ack(repo).await;
    let receipt = job.receipt(&decision.decision_id);
    assert!(job.commit(repo, None).await.is_err());
    for (field, bad) in [
        ("epoch", json!(1)),
        ("attempt", json!(2)),
        ("worker_id", json!("other")),
        ("content_sha256", json!(hash("wrong"))),
        ("detail", json!("pmev-decision-v1 bogus")),
    ] {
        let mut changed = receipt.clone();
        changed[field] = bad;
        assert!(job.commit(repo, Some(&changed)).await.is_err(), "{field}");
    }
    let (l, r) = tokio::join!(
        job.commit(repo, Some(&receipt)),
        job.commit(repo, Some(&receipt))
    );
    l.unwrap();
    r.unwrap();
    assert_eq!(
        repo.formal_decide(&job.execution).await.unwrap(),
        Some(decision)
    );
    let result: (String, i64, i64) = sqlx::query_as(
        "SELECT status,(SELECT count(*) FROM formal_compute_decisions),
         (SELECT count(*) FROM points_claim_outbox) FROM nodes",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(result, ("VERIFIED".into(), 1, 1));
    let correct: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM points_claim_outbox p JOIN nodes n
         ON p.node_id = n.node_id AND p.task_id = n.task_id AND p.node_version = n.version
         WHERE p.claim_type='PROOF_SOLVED' AND p.task_id='t1' AND p.node_id='n1'
           AND p.member_id='submit1')",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert!(correct);
    f.close().await;
}

#[tokio::test]
async fn revocation_first_persists_denial_then_center_can_reject() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let original = f.permit().await;
    let mut job = f.job(2, &original).await;
    let repo = &f.repo;
    let db = f.pool.pool();
    let mut holder = db.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid() FROM member_tokens FOR UPDATE")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let (denied, _, revoked) = tokio::join!(
        async {
            wait_for_waiter(db, pid).await;
            repo.formal_decide(&job.execution).await
        },
        async {
            let revoking = wait_for_waiter(db, pid).await;
            wait_for_waiter(db, revoking).await;
            holder.commit().await.unwrap();
        },
        repo.revoke_member_token("pat", job.proof.now),
    );
    revoked.unwrap();
    let denied = denied.unwrap().unwrap();
    assert!(!denied.approved && !denied.retired);
    job.ack(repo).await;
    let denied_execution = job.execution.clone();
    let r = &mut job.execution;
    r.lease_id = "lease-0000000000000002".into();
    r.lease_epoch = 56;
    r.worker_id = "draft-123456789abc".into();
    r.member_id = "reviewer".into();
    r.permit_id = None;
    r.generation = 0;
    r.certificate_sha256 = None;
    r.passed = false;
    assert!(repo.formal_decide(r).await.is_err());
    r.scope = hash("formal-center-v1\nenv");
    sqlx::query(
        r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
          VALUES(2,'Reviewer','Reviewer','["draft_verifier"]',1.0)"#,
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member_tokens
            (token_id,token_hash,token_hint,member_id,role,roles,created_at)
          VALUES ('review-pat',$1,'fixture','Reviewer','draft_verifier','["draft_verifier"]',1.0)"#,
    )
    .bind("123456789abc".repeat(6))
    .execute(db)
    .await
    .unwrap();
    let separate = f.job(4, &original).await;
    let mut draft_rerun = r.clone();
    draft_rerun.request_id = separate.execution.request_id;
    draft_rerun.request_sha256 = separate.execution.request_sha256;
    let ordinary = repo.formal_decide(&draft_rerun).await.unwrap().unwrap();
    assert!(!ordinary.approved && ordinary.retired);
    repo.set_member_token_trusted("review-pat", true, job.proof.now)
        .await
        .unwrap();
    assert_eq!(
        repo.formal_decide(&draft_rerun).await.unwrap(),
        Some(ordinary)
    );
    r.lease_epoch -= 1;
    assert!(repo.formal_decide(r).await.is_err());
    r.lease_epoch += 1;
    let center = repo.formal_decide(r).await.unwrap().unwrap();
    assert!(center.approved);
    repo.revoke_member_token("review-pat", job.proof.now)
        .await
        .unwrap();
    assert_eq!(repo.formal_decide(r).await.unwrap(), Some(center.clone()));
    let next = f.job(3, &original).await;
    let mut revoked_center = r.clone();
    revoked_center.request_id = next.execution.request_id;
    revoked_center.request_sha256 = next.execution.request_sha256;
    let revoked = repo.formal_decide(&revoked_center).await.unwrap().unwrap();
    assert!(revoked.retired && !revoked.approved);
    let result = json!({"execution_class":"PROOF_REJECTED","ok":false,"verified":false,
        "trusted":true,"verifier_worker_id":"signer"})
    .to_string();
    let envelope = job.envelope.to_string();
    assert!(repo
        .complete_external_job(&job.id, &envelope, &result, false, job.proof.now)
        .await
        .is_err());
    assert!(repo
        .complete_external_job_with_decision(
            &job.id,
            &envelope,
            &result,
            false,
            Some(&job.receipt(&denied.decision_id)),
            job.proof.now
        )
        .await
        .is_err());
    let settled = repo
        .complete_external_job_with_decision(
            &job.id,
            &envelope,
            &result,
            false,
            Some(&job.receipt(&center.decision_id)),
            job.proof.now,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!settled.pending);
    assert_eq!(
        repo.formal_decide(&denied_execution).await.unwrap(),
        Some(denied)
    );
    let state: (String, i64) = sqlx::query_as(
        "SELECT status,(SELECT count(*) FROM formal_compute_decisions WHERE approved) FROM nodes WHERE node_id='n2'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(state, ("OPEN".into(), 1));
    let claims: i64 = sqlx::query_scalar("SELECT count(*) FROM points_claim_outbox")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(claims, 0);
    f.close().await;
}

#[tokio::test]
async fn only_the_pinned_late_receipt_can_update_the_audit() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let job = f.job(1, &f.permit().await).await;
    let result = f.repo.formal_decide(&job.execution).await.unwrap().unwrap();
    assert!(result.approved);
    let db = f.pool.pool();
    sqlx::query("UPDATE nodes SET status='OPEN',verifying_job_id=NULL WHERE node_id=$1")
        .bind(&job.proof.node_id)
        .execute(db)
        .await
        .unwrap();
    let stored = f.repo.get_external_job(&job.id).await.unwrap().unwrap();
    f.repo
        .reconcile_unconfirmed_proof(
            &stored,
            r#"{"execution_class":"ENV_FAULT","retryable":false}"#,
            job.proof.now,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!f.repo.formal_job_retired(&job.id).await.unwrap());
    let receipt = job.receipt(&result.decision_id);
    let mut wrong = receipt.clone();
    wrong["attempt"] = json!(8);
    assert!(f
        .repo
        .verify_late_formal_receipt(&job.id, &wrong)
        .await
        .is_err());
    assert!(job.commit(&f.repo, Some(&wrong)).await.is_err());
    f.repo
        .verify_late_formal_receipt(&job.id, &receipt)
        .await
        .unwrap();
    job.commit(&f.repo, Some(&receipt)).await.unwrap();
    let status: (String, String, i64) = sqlx::query_as(
        "SELECT n.status,f.status,(SELECT count(*) FROM points_claim_outbox)
         FROM nodes n CROSS JOIN external_verifier_followup f WHERE f.late",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(status, ("OPEN".into(), "passed".into(), 0));
    f.close().await;
}

#[tokio::test]
async fn retire_only_exact_superseded_or_already_closed_job() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let permit = f.permit().await;
    for n in [1, 2] {
        let job = f.job(n, &permit).await;
        sqlx::query("UPDATE nodes SET status='OPEN',verifying_job_id=NULL WHERE node_id=$1")
            .bind(&job.proof.node_id)
            .execute(f.pool.pool())
            .await
            .unwrap();
        if n == 2 {
            let stored = f.repo.get_external_job(&job.id).await.unwrap().unwrap();
            let done = f
                .repo
                .reconcile_unconfirmed_proof(&stored, r#"{"retryable":false}"#, job.proof.now)
                .await
                .unwrap()
                .unwrap();
            assert!(!done.pending);
        }
        let mut mismatch = job.execution.clone();
        mismatch.request_sha256 = hash("wrong");
        assert!(f.repo.formal_decide(&mismatch).await.is_err());
        let result = f.repo.formal_decide(&job.execution).await.unwrap().unwrap();
        assert!(result.retired && !result.approved);
        assert!(f.repo.formal_job_retired(&job.id).await.unwrap());
        assert_eq!(
            f.repo.formal_decide(&job.execution).await.unwrap(),
            Some(result)
        );
    }
    f.close().await;
}

#[tokio::test]
async fn scope_changes_regrant_quarantine_and_post_lock_expiry() {
    let Some(mut f) = Fixture::new().await else {
        return;
    };
    let db = f.pool.pool();
    let a = f.permit().await;
    let first = f.job(1, &a).await;
    let mut unconfigured = first.execution.clone();
    unconfigured.executor_allowed = false;
    assert!(matches!(
        f.repo.formal_decide(&unconfigured).await,
        Err(DataError::Forbidden(_))
    ));
    let mut wrong = first.execution.clone();
    wrong.center_id = "other".into();
    assert!(f.repo.formal_decide(&wrong).await.is_err());
    wrong = first.execution.clone();
    wrong.request_sha256 = hash("different-envelope");
    assert!(f.repo.formal_decide(&wrong).await.is_err());
    let own = f.job(5, &a).await;
    sqlx::query(
        "UPDATE external_verification_jobs SET authenticated_member='mINer' WHERE job_id=$1",
    )
    .bind(&own.id)
    .execute(db)
    .await
    .unwrap();
    assert!(
        !f.repo
            .formal_decide(&own.execution)
            .await
            .unwrap()
            .unwrap()
            .approved
    );
    f.pat.scope = hash("scope-2");
    let b = f.permit().await;
    assert!(b.generation > a.generation);
    f.pat.scope = a.scope.clone();
    let c = f.permit().await;
    assert!(c.generation > b.generation);
    assert!(
        !f.repo
            .formal_decide(&first.execution)
            .await
            .unwrap()
            .unwrap()
            .approved
    );
    sqlx::query(r#"UPDATE github_members SET roles='["prover"]'"#)
        .execute(db)
        .await
        .unwrap();
    assert!(f.repo.formal_permit(&f.pat).await.unwrap().is_none());
    sqlx::query(r#"UPDATE github_members SET roles='["draft_verifier","prover"]'"#)
        .execute(db)
        .await
        .unwrap();
    let restored = f.job(2, &c).await;
    assert!(
        !f.repo
            .formal_decide(&restored.execution)
            .await
            .unwrap()
            .unwrap()
            .approved
    );
    let d = f.permit().await;
    assert!(d.generation > c.generation);
    let job = f.job(3, &d).await;
    let mut holder = db.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM external_verification_jobs WHERE job_id=$1 FOR UPDATE",
    )
    .bind(&job.id)
    .fetch_one(&mut *holder)
    .await
    .unwrap();
    sqlx::query("UPDATE formal_compute_permits SET expires_at = floor(extract(epoch FROM clock_timestamp()))+2")
        .execute(db).await.unwrap();
    let (expired, _) = tokio::join!(f.repo.formal_decide(&job.execution), async {
        wait_for_waiter(db, pid).await;
        sqlx::query("SELECT pg_sleep(greatest(0.0,expires_at-extract(epoch FROM clock_timestamp())+0.05)) FROM formal_compute_permits")
                .execute(db).await.unwrap();
        holder.commit().await.unwrap();
    });
    assert!(!expired.unwrap().unwrap().approved);
    let e = f.permit().await;
    assert!(e.generation > d.generation);
    let last = f.job(4, &e).await;
    assert_eq!(
        f.repo
            .demote_tokens_for_quarantined_worker(&e.worker_id, None, job.proof.now)
            .await
            .unwrap(),
        0
    );
    assert!(f.repo.formal_permit(&f.pat).await.unwrap().is_none());
    assert!(
        !f.repo
            .formal_decide(&last.execution)
            .await
            .unwrap()
            .unwrap()
            .approved
    );
    f.close().await;
}
