//! PG16 regressions for delivery lock ordering and lease decisions across skewed Hosts.
use pm_data::{
    AccountAdminRepository, DataError, ExternalVerifierRepository, NodeWriteRepository,
    PgPoolConfig, PgPoolHandle, PgRepositories, PlannerWriteRepository, ProjectRepository,
};
use pm_domain::{
    projects::{Binding, ProjectAction},
    ClaimNodeRequest, CreateExternalVerificationJobRequest, GitHubManagement, PlannerActor,
    ResetNodeReplanRequest, ReviewCountCounterexampleRequest, SaveCheckpointRequest,
};
use std::time::Duration;

#[path = "common/test_schema.rs"]
mod test_schema;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Fixture {
    dsn: String,
    schema: String,
    pool: PgPoolHandle,
    repo: PgRepositories,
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
        // Avoid the pm_* historical fixture clock even in debug builds.
        let schema = test_schema::create_and_migrate(&dsn, "pass4").await;
        let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
            .await
            .unwrap();
        let repo = PgRepositories::new(pool.clone()).with_lease_reclaim_cooldown(300);
        Some(Self {
            dsn,
            schema,
            pool,
            repo,
        })
    }

    async fn finish(self) {
        self.pool.close().await;
        test_schema::drop(&self.dsn, &self.schema).await;
    }

    async fn now(&self) -> f64 {
        sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::float8")
            .fetch_one(self.pool.pool())
            .await
            .unwrap()
    }

    async fn claim(&self) -> ClaimNodeRequest {
        sqlx::raw_sql(
            "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
             VALUES ('t','Demo','True','[]','lean','owner');
             INSERT INTO nodes(task_id,node_id,status,statement,imports)
             VALUES ('t','n','OPEN','True','[]');",
        )
        .execute(self.pool.pool())
        .await
        .unwrap();
        let req = ClaimNodeRequest {
            node_id: "n".into(),
            member_key: "Ada".into(),
            agent_id: "Ada:1".into(),
            model_id: "test".into(),
            model_family: "test".into(),
            harness: "test".into(),
            lease_ttl_seconds: 600.,
            initial_activity_ttl_seconds: 300.,
            now: self.now().await,
            ..Default::default()
        };
        assert_eq!(
            self.repo
                .claim_node(&req, &|_| false)
                .await
                .unwrap()
                .lease_epoch,
            1
        );
        req
    }

    async fn assert_released(&self, before: f64, status: &str) {
        let (released, ended): (f64, f64) = sqlx::query_as(
            "SELECT n.lease_released_at, s.ended_at FROM nodes n
             JOIN contribution_sessions s USING (node_id,lease_epoch)
             WHERE n.node_id='n' AND n.status=$1 AND s.outcome <> 'ACTIVE'",
        )
        .bind(status)
        .fetch_one(self.pool.pool())
        .await
        .unwrap();
        assert!(
            (before..=self.now().await).contains(&released),
            "{released} < {before} or in future"
        );
        assert_eq!(ended, released);
    }
}

#[tokio::test]
async fn slow_checkpoint_cannot_bypass_reclaim_cooldown() -> TestResult {
    let Some(f) = Fixture::new().await else {
        return Ok(());
    };
    let claim = f.claim().await;
    let before = f.now().await;
    f.repo
        .save_checkpoint(&SaveCheckpointRequest {
            node_id: claim.node_id.clone(),
            member_key: claim.member_key.clone(),
            agent_id: claim.agent_id.clone(),
            lease_epoch: Some(1),
            release: true,
            now: before - 7200.,
            ..Default::default()
        })
        .await?;
    assert!(matches!(
        f.repo.claim_node(&claim, &|_| false).await,
        Err(DataError::ReclaimCooldown(1..=300))
    ));
    f.assert_released(before, "OPEN").await;
    f.finish().await;
    Ok(())
}

fn proof_job(now: f64) -> CreateExternalVerificationJobRequest {
    CreateExternalVerificationJobRequest {
        job_id: format!("vj_{:032x}", 1),
        operation: "submit_proof".into(),
        node_id: "n".into(),
        task_id: "t".into(),
        node_version: 1,
        lease_epoch: 1,
        agent_id: "Ada:1".into(),
        member_id: "Ada".into(),
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        submission_id: "sub".into(),
        explicit_submission: true,
        request_digest: "a".repeat(64),
        payload_json: "{}".into(),
        verifier_target: "trusted".into(),
        verifier_request_id: "pending-j".into(),
        verifier_request_json: "{}".into(),
        lease_ttl_seconds: 1200.,
        now,
    }
}

#[tokio::test]
async fn reservation_and_ack_credit_primary_time() -> TestResult {
    let Some(f) = Fixture::new().await else {
        return Ok(());
    };
    f.claim().await;
    let before = f.now().await;
    let req = proof_job(before - 7200.);
    let job = f.repo.reserve_external_job(&req).await?.record;
    assert!((before..=f.now().await).contains(&job.created_at));
    assert_eq!(job.updated_at, job.created_at);
    f.repo
        .attach_external_job_request(&job.job_id, "ack", "{}", before + 7200.)
        .await?
        .unwrap();
    let (extension, expiry, activity): (f64, f64, f64) = sqlx::query_as(
        "SELECT j.lease_extension_until, n.lease_expires_at, s.last_activity_at
         FROM external_verification_jobs j JOIN nodes n USING(node_id,lease_epoch)
         JOIN contribution_sessions s USING(node_id,lease_epoch)
         WHERE n.initial_activity_deadline_at IS NULL",
    )
    .fetch_one(f.pool.pool())
    .await?;
    assert_eq!(extension, job.created_at + req.lease_ttl_seconds);
    assert_eq!(expiry, extension);
    assert_eq!(activity, job.created_at);
    let before = f.now().await;
    f.repo
        .complete_external_job(&job.job_id, "{}", "{}", false, before - 7200.)
        .await?
        .unwrap();
    f.assert_released(before, "OPEN").await;
    f.finish().await;
    Ok(())
}

#[tokio::test]
async fn unconfirmed_proof_requires_both_expiry_and_an_hour_of_probes() -> TestResult {
    let Some(f) = Fixture::new().await else {
        return Ok(());
    };
    f.claim().await;
    let before = f.now().await;
    let job = f
        .repo
        .reserve_external_job(&proof_job(before))
        .await?
        .record;
    let probe = |now| f.repo.reconcile_unconfirmed_proof(&job, "{}", now);
    // A pending legacy job can still have its original LEASED node.
    sqlx::query("UPDATE nodes SET status='LEASED', verifying_job_id=NULL")
        .execute(f.pool.pool())
        .await?;
    assert!(probe(before + 7200.).await?.unwrap().pending);
    sqlx::query("UPDATE nodes SET status='VERIFYING', verifying_job_id=$1")
        .bind(&job.job_id)
        .execute(f.pool.pool())
        .await?;
    assert!(probe(before - 7200.).await?.unwrap().pending);
    let since: f64 = sqlx::query_scalar("SELECT unconfirmed_since FROM external_verification_jobs")
        .fetch_one(f.pool.pool())
        .await?;
    assert!((before..=f.now().await).contains(&since));
    // Even with a full hour of probes a fast Host can't end a live lease.
    sqlx::query("UPDATE external_verification_jobs SET unconfirmed_since=$1")
        .bind(before - 3601.)
        .execute(f.pool.pool())
        .await?;
    assert!(probe(before + 7200.).await?.unwrap().pending);
    sqlx::query("UPDATE nodes SET lease_expires_at=$1")
        .bind(before - 1.)
        .execute(f.pool.pool())
        .await?;
    // Expiry alone is insufficient when the first probe was recent.
    sqlx::query("UPDATE external_verification_jobs SET unconfirmed_since=$1")
        .bind(since)
        .execute(f.pool.pool())
        .await?;
    assert!(probe(before + 7200.).await?.unwrap().pending);
    sqlx::query("UPDATE external_verification_jobs SET unconfirmed_since=$1")
        .bind(before - 3601.)
        .execute(f.pool.pool())
        .await?;
    let release = f.now().await;
    assert!(!probe(before - 7200.).await?.unwrap().pending);
    f.assert_released(release, "OPEN").await;
    f.finish().await;
    Ok(())
}

#[tokio::test]
async fn heartbeat_and_slot_takeover_use_the_same_sixty_second_window() -> TestResult {
    let Some(f) = Fixture::new().await else {
        return Ok(());
    };
    let before = f.now().await;
    let attach = |hash, now| f.repo.prover_attach("Ada", "issuer", 1, "Ada:1", hash, now);
    attach("first", before - 7200.).await?;
    f.claim().await;
    assert!(matches!(
        attach("second", before + 7200.).await,
        Err(DataError::Conflict(_))
    ));
    let pulse = f.repo.prover_pulse("first", false, before + 7200.).await?;
    assert_eq!(pulse.node_id.as_deref(), Some("n"));
    let seen: f64 = sqlx::query_scalar("SELECT last_seen_at FROM prover_instances")
        .fetch_one(f.pool.pool())
        .await?;
    assert!((before..=f.now().await).contains(&seen));
    sqlx::query(
        "UPDATE prover_instances SET last_seen_at=extract(epoch FROM clock_timestamp()) - 60",
    )
    .execute(f.pool.pool())
    .await?;
    assert!(matches!(
        f.repo.prover_pulse("first", false, before - 7200.).await,
        Err(DataError::NotFound(_))
    ));
    let release = f.now().await;
    attach("second", before - 7200.).await?;
    f.assert_released(release, "OPEN").await;
    f.finish().await;
    Ok(())
}

#[tokio::test]
async fn account_revocations_close_sessions_on_primary_time() -> TestResult {
    for path in ["prover", "logout", "membership", "last_pat", "one_pat"] {
        let Some(f) = Fixture::new().await else {
            return Ok(());
        };
        let db = f.pool.pool();
        sqlx::raw_sql(
            r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
               VALUES (1,'ada','Ada','["prover"]',1);
               INSERT INTO github_sessions(session_hash,github_id,login,expires_at)
               VALUES ('issuer',1,'ada',extract(epoch FROM clock_timestamp())+600);
               INSERT INTO member_tokens(token_id,token_hash,token_hint,member_id,role,roles,created_at)
               VALUES ('t1','issuer','test','Ada','prover','["prover"]',1);"#,
        ).execute(db).await?;
        f.repo
            .prover_attach("Ada", "issuer", 1, "Ada:1", "session", f.now().await)
            .await?;
        f.claim().await;
        let before = f.now().await;
        let slow = before - 7200.;
        match path {
            "prover" => {
                f.repo
                    .prover_revoke("Ada", "Ada:1", "session", slow)
                    .await?
            }
            "logout" => assert!(f.repo.delete_github_session("issuer").await?),
            "membership" => {
                let remove = GitHubManagement::Membership {
                    uid: 1,
                    roles: None,
                    expected_roles: None,
                };
                f.repo.manage_github(remove, slow).await?;
            }
            "last_pat" | "one_pat" => {
                if path == "one_pat" {
                    sqlx::query(
                        r#"INSERT INTO member_tokens(token_id,token_hash,token_hint,member_id,role,roles,created_at)
                           VALUES ('t2','other','test','Ada','prover','["prover"]',1)"#,
                    ).execute(db).await?;
                }
                f.repo.revoke_own_member_token("Ada", "t1", slow).await?;
            }
            _ => unreachable!(),
        }
        f.assert_released(before, "OPEN").await;
        f.finish().await;
    }
    Ok(())
}

#[tokio::test]
async fn replan_closes_session_on_primary_clock() -> TestResult {
    let Some(f) = Fixture::new().await else {
        return Ok(());
    };
    f.claim().await;
    let actor = PlannerActor {
        role: "planner".into(),
        member_id: Some("owner".into()),
    };
    let before = f.now().await;
    let reset = ResetNodeReplanRequest {
        node_id: "n".into(),
        now: before - 7200.,
    };
    f.repo.replan_node(&actor, &reset).await?;
    f.assert_released(before, "OPEN").await;
    f.finish().await;
    Ok(())
}

#[tokio::test]
async fn confirming_counterexample_releases_on_primary_clock() -> TestResult {
    let Some(f) = Fixture::new().await else {
        return Ok(());
    };
    f.claim().await;
    let failure_id = sqlx::query_scalar(
        "INSERT INTO negative_cache(node_id,version,failure_class,strategy_fingerprint,tried_approach,
            lean_error_digest,verifiable_fact,recommended_action,model_family,compiler_fact,
            compiler_digest,count_counterexample)
         VALUES ('n',1,'STATEMENT_FALSE','','','','','','','','','{}') RETURNING id",
    ).fetch_one(f.pool.pool()).await?;
    let actor = PlannerActor {
        role: "planner".into(),
        member_id: Some("owner".into()),
    };
    let before = f.now().await;
    let review = ReviewCountCounterexampleRequest {
        node_id: "n".into(),
        failure_id,
        confirm: true,
        review_note: "confirmed".into(),
        now: before - 7200.,
    };
    f.repo.review_count_counterexample(&actor, &review).await?;
    f.assert_released(before, "NEEDS_REPLAN").await;
    f.finish().await;
    Ok(())
}

// Count actual work-row waiters in this schema, without relying on sleeps
// or on the order in which Tokio schedules the two repository calls.
async fn wait_for_work_locks(pool: &PgPoolHandle, expected: i64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let blocked: i64 = sqlx::query_scalar(
                "SELECT count(DISTINCT pid) FROM pg_locks
                 WHERE relation='pm_work_items'::regclass AND granted
                   AND cardinality(pg_blocking_pids(pid)) > 0",
            )
            .fetch_one(pool.pool())
            .await
            .unwrap();
            if blocked == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("work lock contention did not materialize");
}

#[tokio::test]
async fn sweeps_lock_verifications_then_work_in_bench_order() -> TestResult {
    let Some(f) = Fixture::new().await else {
        return Ok(());
    };
    let pool = f.pool.pool();
    // Reverse both heap and active-index order relative to the bench trigger.
    sqlx::raw_sql(
        "INSERT INTO pm_projects(project_id,title,owner_id,members) VALUES ('p','test','owner','{}');
         INSERT INTO pm_bench_manifests VALUES ('p','b','v1','{}');
         INSERT INTO pm_project_benches VALUES ('p','b','v1',1,true);
         INSERT INTO pm_work_items(project_id,work_id,bench_id,manifest_version,kind,title,spec,created_by,version)
         SELECT 'p',id,'b','v1','test','test','{}','owner',2 FROM (VALUES ('w2'),('w1')) w(id);
         INSERT INTO pm_deliveries(project_id,delivery_id,work_id,version,author_id,lease_epoch,
             request_id,kind,input_fingerprint,config_sha256,evidence_level,content,content_sha256,
             review_status,reviewer_id,review_note)
         SELECT 'p','d'||work_id,work_id,1,'author',1,'req','report','test',repeat('a',64),
             'test','test',repeat('b',64),'needs_revision','owner','revise'
         FROM pm_work_items ORDER BY work_id DESC;
         INSERT INTO pm_delivery_verifications(project_id,delivery_id,work_id,work_version,
             bench_id,manifest_version,delivery_kind,capability,delivery_content_sha256,updated_at)
         SELECT 'p',delivery_id,work_id,1,'b','v1','report','lean4:l1',content_sha256,
             clock_timestamp() - CASE WHEN work_id='w2' THEN interval '1 hour' ELSE interval '0' END
         FROM pm_deliveries ORDER BY work_id DESC;",
    ).execute(pool).await?;

    let mut gate = pool.begin().await?;
    sqlx::query("SELECT FROM pm_work_items WHERE work_id='w1' FOR UPDATE")
        .fetch_one(&mut *gate)
        .await?;
    let repo = f.repo.clone();
    let bind = tokio::spawn(async move {
        let action = ProjectAction::Bind(
            "b".into(),
            Binding {
                expected_revision: 1,
                enabled: false,
                manifest: None,
            },
        );
        repo.project_action("p", Some("owner"), &action, Duration::from_secs(600), None)
            .await
    });
    wait_for_work_locks(&f.pool, 1).await;
    let sweep = |repo: PgRepositories| async move {
        repo.skip_superseded_delivery_verifications("lean4:l1", Some("p"), None)
            .await
    };
    let first = tokio::spawn(sweep(f.repo.clone()));
    wait_for_work_locks(&f.pool, 2).await;

    // If the sweep took w2 before w1 the bind would deadlock on w2 as
    // soon as we let go of w1. Both verifications must already be fenced.
    sqlx::query("SELECT FROM pm_work_items WHERE work_id='w2' FOR UPDATE NOWAIT")
        .fetch_one(&mut *gate)
        .await?;
    let unlocked = sqlx::query("SELECT FROM pm_delivery_verifications FOR UPDATE SKIP LOCKED")
        .fetch_all(&mut *gate)
        .await?;
    assert!(unlocked.is_empty());
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), sweep(f.repo.clone())).await??,
        0
    );
    gate.commit().await?;
    assert_eq!(bind.await??["revision"], 2);
    assert_eq!(first.await??, 2);
    let skipped: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pm_delivery_verifications WHERE dispatch_state='skipped'",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(skipped, 2);
    f.finish().await;
    Ok(())
}
