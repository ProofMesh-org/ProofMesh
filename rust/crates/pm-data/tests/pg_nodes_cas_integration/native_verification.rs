use super::*;

#[tokio::test]
async fn native_verification_replays_receipts_without_dispatch() {
    let Some(dsn) = test_dsn() else { return };
    let schema = format!(
        "pm_receipts_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let config = PgPoolConfig::new(&dsn).with_schema(&schema);
    bootstrap::migrate(&config).await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let repo = PgRepositories::new(pool.clone()).with_native_verification(true);
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('native','Demo','True','[]','lean')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,status,statement,imports)
         VALUES ('native','leaf','OPEN','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "leaf".into(),
            agent_id: "ada:1".into(),
            member_key: "ada".into(),
            lease_ttl_seconds: 600.,
            initial_activity_ttl_seconds: 300.,
            now: 100.,
            ..Default::default()
        })
        .await
        .unwrap();
    let req = EnqueueVerificationJobRequest {
        operation: "submit_proof".into(),
        node_id: "leaf".into(),
        agent_id: "ada:1".into(),
        member_id: "ada".into(),
        authenticated_member: Some("ada".into()),
        lease_epoch: Some(lease.lease_epoch),
        submission_id: Some("proof".into()),
        explicit_submission: true,
        request_digest: "digest".into(),
        request_json: r#"{"proof_body":"by trivial"}"#.into(),
        now: 102.,
        ..Default::default()
    };

    // A direct commit releases the lease and stores a receipt without a public job.
    let committed = repo
        .commit_verified_proof(&CommitVerifiedProofRequest {
            node_id: req.node_id.clone(),
            agent_id: req.agent_id.clone(),
            member_key: req.member_id.clone(),
            lease_epoch: lease.lease_epoch,
            expected_version: lease.version,
            proof_body: "by trivial".into(),
            submission_id: req.submission_id.clone(),
            request_digest: Some(req.request_digest.clone()),
            now: 101.,
            ..Default::default()
        })
        .await
        .unwrap();
    let job = repo.enqueue_verification_job(&req).await.unwrap();
    assert_eq!(job.status, "DONE");
    assert!(!job.pending);
    let result: serde_json::Value =
        serde_json::from_str(job.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(result["commit"], serde_json::json!(committed));
    assert_eq!(repo.enqueue_verification_job(&req).await.unwrap(), job);

    // An explicit verdict takes precedence over a status field and is preserved.
    let failed = r#"{"ok":false,"status":"VERIFIED","errors":["failed"]}"#;
    sqlx::query(
        "INSERT INTO submission_receipts(operation,member_id,agent_id,node_id,lease_epoch,
         submission_id,request_digest,result_json)
         VALUES ('submit_proof','ada','ada:1','leaf',$1,'failed','digest',$2)",
    )
    .bind(lease.lease_epoch)
    .bind(failed)
    .execute(pool.pool())
    .await
    .unwrap();
    let rejected = repo
        .enqueue_verification_job(&EnqueueVerificationJobRequest {
            submission_id: Some("failed".into()),
            ..req
        })
        .await
        .unwrap();
    assert_eq!(rejected.status, "FAILED");
    assert!(!rejected.pending);
    assert_eq!(rejected.result_json.as_deref(), Some(failed));
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM verification_jobs")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(jobs, 0);
    assert!(!repo.settle_native_verification(103.).await.unwrap());
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(pool.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn native_verification_survives_restart_and_fences_stale_proofs() {
    let Some(dsn) = test_dsn() else { return };
    let schema = format!(
        "pm_native_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros()
    );
    let config = PgPoolConfig::new(&dsn).with_schema(&schema);
    bootstrap::migrate(&config).await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let repo = PgRepositories::new(pool.clone()).with_native_verification(true);
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
        VALUES ('native','Demo','True','[]','lean')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    for (node, operation, status) in [
        ("draft", "verify_draft", "DONE"),
        ("proof", "submit_proof", "DONE"),
        ("stale", "submit_proof", "FAILED"),
        ("unchecked", "submit_proof", "FAILED"),
    ] {
        sqlx::query(
            "INSERT INTO nodes(task_id,node_id,status,statement,imports)
            VALUES ('native',$1,'OPEN','True','[]')",
        )
        .bind(node)
        .execute(pool.pool())
        .await
        .unwrap();
        let lease = repo
            .claim_node(&ClaimNodeRequest {
                node_id: node.into(),
                agent_id: "ada:1".into(),
                member_key: "ada".into(),
                lease_ttl_seconds: 600.,
                initial_activity_ttl_seconds: 300.,
                now: 100.,
                ..Default::default()
            })
            .await
            .unwrap();
        let req = EnqueueVerificationJobRequest {
            operation: operation.into(),
            node_id: node.into(),
            agent_id: "ada:1".into(),
            member_id: "ada".into(),
            authenticated_member: Some("ada".into()),
            instance_session: None,
            caller_role: Some("prover".into()),
            lease_epoch: Some(lease.lease_epoch),
            submission_id: Some("sub_native".into()),
            explicit_submission: true,
            request_digest: "native_test".into(),
            request_json: r#"{"proof_body":"by trivial","helpers":""}"#.into(),
            lease_ttl_seconds: 600.,
            now: 101.,
        };
        let job = repo.enqueue_verification_job(&req).await.unwrap();
        assert_eq!(job.status, "RUNNING");
        assert_eq!(
            repo.enqueue_verification_job(&req).await.unwrap().job_id,
            job.job_id
        );
        assert!(!repo.settle_native_verification(102.).await.unwrap());
        let report = serde_json::json!({"ok":true,"compiler_checked":node!="unchecked","guard_ok":true,"backend":"lean"});
        let (tier, source, target): (String, String, String) = sqlx::query_as(
            "UPDATE verification_jobs SET status='DONE',result_json=$2
            WHERE node_id=$1 RETURNING trust_tier,source,COALESCE(audit_target,'')",
        )
        .bind(node)
        .bind(report.to_string())
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(
            tier,
            if node == "draft" {
                "DRAFT"
            } else {
                "AUTHORITATIVE"
            }
        );
        assert!(source.contains("theorem goal"));
        if node == "draft" {
            assert!(target.is_empty());
        } else {
            assert_eq!(target, format!("ProofMesh.Node_{node}.goal"));
        }
        if node == "stale" {
            sqlx::query("UPDATE nodes SET lease_epoch=lease_epoch+1 WHERE node_id=$1")
                .bind(node)
                .execute(pool.pool())
                .await
                .unwrap();
        }
        let restarted = PgRepositories::new(pool.clone());
        assert!(restarted.settle_native_verification(103.).await.unwrap());
        assert!(!restarted.settle_native_verification(104.).await.unwrap());
        let public = repo
            .get_verification_job(&job.job_id, 105.)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(public.status, status);
        let actual: String = sqlx::query_scalar("SELECT status FROM nodes WHERE node_id=$1")
            .bind(node)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(
            actual,
            if node == "proof" {
                "VERIFIED"
            } else {
                "LEASED"
            }
        );
    }
}

fn graph_request(parent: &str, deps: &[&str]) -> CommitDecompositionRequest {
    CommitDecompositionRequest {
        operation: "submit_refinement".into(),
        parent_node_id: parent.into(),
        agent_id: "ada:1".into(),
        member_key: "ada".into(),
        lease_epoch: Some(1),
        submission_id: Some(format!("split_{parent}")),
        request_digest: Some(format!("digest_{parent}")),
        glue_proof: format!("by exact {parent}_1"),
        children: (1..=2)
            .map(|i| ChildNodeSpec {
                node_id: format!("{parent}_{i}"),
                statement: "True".into(),
                difficulty: "normal".into(),
                depends_on: if i == 1 {
                    deps.iter().map(|s| s.to_string()).collect()
                } else {
                    vec![]
                },
                ..Default::default()
            })
            .collect(),
        now: 101.,
        ..Default::default()
    }
}

#[tokio::test]
async fn decomposition_graph_checks_all_live_edges_before_dispatch_and_commit() {
    let Some(dsn) = test_dsn() else { return };
    let (pool, repo, schema) = native_queue(&dsn).await;
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
        VALUES ('other','Other','True','[]','lean')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO nodes(task_id,node_id,statement,imports,status,parent_node_id,depends_on)
        VALUES ('native','root','True','[]','OPEN',NULL,'[]'),
               ('native','x','True','[]','DECOMPOSED',NULL,'[]'),
               ('native','y','True','[]','DECOMPOSED',NULL,'[]'),
               ('native','z','True','[]','OPEN','y','["root"]'),
               ('native','old','True','[]','PRUNED',NULL,'[]'),
               ('other','foreign_node','True','[]','OPEN',NULL,'[]'),
               ('native','base','True','[]','OPEN',NULL,'[]')"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_edges(task_id,parent_id,child_id)
        VALUES ('native','x','y'), ('native','base','old')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    repo.claim_node(&ClaimNodeRequest {
        node_id: "root".into(),
        agent_id: "ada:1".into(),
        member_key: "ada".into(),
        now: 100.,
        lease_ttl_seconds: 600.,
        ..Default::default()
    })
    .await
    .unwrap();

    // x -> y (shared) -> z (ordinary child) -> root (dependency).
    for dep in ["root_1", "root", "x", "old", "missing", "foreign_node"] {
        let request = graph_request("root", &[dep]);
        let result = repo.commit_decomposition(&request).await;
        assert!(
            matches!(result, Err(DataError::Conflict(_))),
            "{dep}: {result:?}"
        );
    }
    let mut siblings = graph_request("root", &["root_2"]);
    siblings.children[1].depends_on = vec!["root_1".into()];
    assert!(matches!(
        repo.commit_decomposition(&siblings).await,
        Err(DataError::Conflict(_))
    ));
    let mut shared = graph_request("root", &[]);
    shared.shared_child_ids.push("x".into());
    assert!(matches!(
        repo.commit_decomposition(&shared).await,
        Err(DataError::Conflict(_))
    ));
    let unchanged: (String, i64, i64, i64) = sqlx::query_as(
        "SELECT status,(SELECT count(*) FROM verification_jobs),
          (SELECT count(*) FROM nodes WHERE parent_node_id='root'),
          (SELECT count(*) FROM submission_receipts) FROM nodes WHERE node_id='root'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(unchanged, ("LEASED".into(), 0, 0, 0));

    // While glue is pending, a new edge makes the proposed split cyclic.
    let request = graph_request("root", &["root_2", "base", "root_2"]);
    let channel = queue_channel_for_schema(Some(&schema));
    let mut listener = PgQueueNotifier::connect(&pool, &channel, Duration::from_secs(4))
        .await
        .unwrap();
    let change = async {
        let event = listener.wait_for_event().await.unwrap().unwrap();
        let id = event.payload.strip_prefix("verification_queued:").unwrap();
        sqlx::query(r#"UPDATE nodes SET depends_on='["root"]' WHERE node_id='base'"#)
            .execute(pool.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE verification_jobs SET status='DONE' WHERE job_id=$1")
            .bind(id)
            .execute(pool.pool())
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(repo.commit_decomposition(&request), change);
    assert!(matches!(result, Err(DataError::Conflict(msg)) if msg.contains("cycle")));

    // Exercise the same write transaction with an already verified caller.
    sqlx::query("UPDATE nodes SET depends_on='[]' WHERE node_id='base'")
        .execute(pool.pool())
        .await
        .unwrap();
    let verified = PgRepositories::new(pool.clone());
    let outcome = verified.commit_decomposition(&request).await.unwrap();
    assert_eq!(outcome.status, "DECOMPOSED");
    let deps: String = sqlx::query_scalar("SELECT depends_on FROM nodes WHERE node_id='root_1'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(deps, r#"["root_2","base"]"#);
    assert!(
        verified
            .commit_decomposition(&request)
            .await
            .unwrap()
            .replayed
    );
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(pool.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn decomposition_graph_serializes_disjoint_parent_dependency_writes() {
    let Some(dsn) = test_dsn() else { return };
    let (pool, _, schema) = native_queue(&dsn).await;
    let repo = PgRepositories::new(pool.clone());
    // Independent node lock sets (a,u) and (b,v). Either split is valid
    // alone, but together they would add a -> a_1 -> u -> b -> b_1 -> v -> a.
    sqlx::query(
        r#"INSERT INTO nodes(task_id,node_id,statement,imports,status,claimed_by,
            lease_epoch,lease_expires_at,depends_on)
        VALUES ('native','a','True','[]','LEASED','ada:1',1,600.,'[]'),
               ('native','b','True','[]','LEASED','ada:1',1,600.,'[]'),
               ('native','u','True','[]','OPEN',NULL,0,NULL,'["b"]'),
               ('native','v','True','[]','OPEN',NULL,0,NULL,'["a"]')"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let a = graph_request("a", &["u"]);
    let b = graph_request("b", &["v"]);
    let (left, right) = tokio::join!(repo.commit_decomposition(&a), repo.commit_decomposition(&b));
    match (left, right) {
        (Ok(_), Err(DataError::Conflict(message))) | (Err(DataError::Conflict(message)), Ok(_)) => {
            assert!(message.contains("cycle"))
        }
        other => panic!("expected exactly one commit and one cycle conflict: {other:?}"),
    }
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT count(*), (SELECT count(*) FROM submission_receipts)
         FROM nodes WHERE parent_node_id IS NOT NULL",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (2, 1));
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(pool.pool())
        .await
        .unwrap();
}

async fn native_queue(dsn: &str) -> (PgPoolHandle, PgRepositories, String) {
    let schema = format!(
        "pm_native_queue_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let config = PgPoolConfig::new(dsn).with_schema(&schema);
    bootstrap::migrate(&config).await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let repo = PgRepositories::new(pool.clone())
        .with_native_verification(true)
        .with_notify_channel(queue_channel_for_schema(Some(&schema)));
    let pin = "ab".repeat(32);
    let pins = serde_json::json!({"modules":{"Main":{"build_sha256":pin},"Mathlib.X":{"build_sha256":pin}}});
    sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,allowed_imports,trusted_module_versions)
        VALUES ('native','Demo','True','[]','lean',$1,$2)")
        .bind(r#"["Mathlib","Mathlib.Data.Nat","Mathlib.X","Main","Statements","Unused"]"#)
        .bind(pins.to_string()).execute(pool.pool()).await.unwrap();
    (pool, repo, schema)
}

async fn enqueue_native_proof(
    pool: &PgPoolHandle,
    repo: &PgRepositories,
    node: &str,
    imports: &[&str],
) {
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,status,statement,imports)
        VALUES ('native',$1,'OPEN','True','[]')",
    )
    .bind(node)
    .execute(pool.pool())
    .await
    .unwrap();
    if node == "inherited" {
        sqlx::query(
            r#"INSERT INTO nodes(task_id,node_id,status,statement,imports)
            VALUES ('native','dep','VERIFIED','True','["Main","Mathlib","Main"]')"#,
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(r#"UPDATE nodes SET depends_on='["dep"]' WHERE node_id=$1"#)
            .bind(node)
            .execute(pool.pool())
            .await
            .unwrap();
    }
    let lease = repo
        .claim_node(&ClaimNodeRequest {
            node_id: node.into(),
            agent_id: "ada:1".into(),
            member_key: "ada".into(),
            lease_ttl_seconds: 600.,
            initial_activity_ttl_seconds: 300.,
            now: 100.,
            ..Default::default()
        })
        .await
        .unwrap();
    let job = repo
        .enqueue_verification_job(&EnqueueVerificationJobRequest {
            operation: "submit_proof".into(),
            node_id: node.into(),
            agent_id: "ada:1".into(),
            member_id: "ada".into(),
            authenticated_member: Some("ada".into()),
            lease_epoch: Some(lease.lease_epoch),
            submission_id: Some("proof".into()),
            explicit_submission: true,
            request_digest: "digest".into(),
            request_json: serde_json::json!({"proof_body":"by trivial","imports":imports})
                .to_string(),
            lease_ttl_seconds: 600.,
            now: 101.,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(job.status, "RUNNING");
}

#[tokio::test]
async fn native_settlement_drains_invalid_jobs_before_a_valid_proof() {
    let Some(dsn) = test_dsn() else { return };
    let (pool, repo, schema) = native_queue(&dsn).await;
    let nodes = ["bad_json", "missing", "bad_imports", "wrong_tier", "valid"];
    for node in nodes {
        enqueue_native_proof(&pool, &repo, node, &[]).await;
    }
    sqlx::query(
        "UPDATE public_verification_jobs SET request_json=CASE node_id
        WHEN 'bad_json' THEN '{' WHEN 'missing' THEN NULL ELSE request_json END",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE verification_jobs SET status='DONE',result_json=$1,
        allowed_imports=CASE WHEN node_id='bad_imports' THEN '{}' ELSE allowed_imports END,
        trust_tier=CASE WHEN node_id='wrong_tier' THEN 'DRAFT' ELSE trust_tier END",
    )
    .bind(r#"{"ok":true,"compiler_checked":true,"guard_ok":true,"backend":"lean"}"#)
    .execute(pool.pool())
    .await
    .unwrap();
    for node in nodes {
        assert!(repo.settle_native_verification(102.).await.unwrap());
        let (status, attempt, cleared, outcome, state): (String, String, bool, String, String) =
            sqlx::query_as(
                "SELECT p.status,a.state,p.runner IS NULL AND p.runner_expires_at IS NULL,
                    p.result_json,n.status
             FROM public_verification_jobs p JOIN submission_attempts a USING(node_id)
             JOIN nodes n USING(node_id) WHERE node_id=$1",
            )
            .bind(node)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert!(cleared);
        assert_eq!(status, attempt);
        let verdict: serde_json::Value = serde_json::from_str(&outcome).unwrap();
        if node == "valid" {
            assert_eq!(status, "DONE", "{outcome}");
            assert_eq!(state, "VERIFIED");
            assert_eq!(verdict["ok"], true);
        } else {
            assert_eq!(status, "FAILED");
            assert_eq!(state, "LEASED");
            assert_eq!(verdict["ok"], false);
            assert_eq!(verdict["retryable"], false);
            assert!(verdict["errors"][0].is_string());
        }
    }
    assert!(!repo.settle_native_verification(103.).await.unwrap());
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(pool.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn native_required_imports_route_by_name_and_exact_build() {
    use serde_json::json;
    let Some(dsn) = test_dsn() else { return };
    let (pool, repo, schema) = native_queue(&dsn).await;
    let pin = format!("Main@{}", "ab".repeat(32));
    let math_pin = format!("Mathlib.X@{}", "ab".repeat(32));
    for (id, caps) in [
        ("none", json!({})),
        ("math", json!({"mathlib_available":true,"modules":[]})),
        ("build", json!({"module_builds":[pin]})),
        (
            "wrong",
            json!({"modules":["Statements","Mathlib","Main"],"module_builds":[format!("Main@{}", "cd".repeat(32))]}),
        ),
        (
            "mixed",
            json!({"mathlib_rev":"ab".repeat(20),"modules":["Statements"],"module_builds":[pin]}),
        ),
        ("pinned_math", json!({"module_builds":[math_pin]})),
    ] {
        sqlx::query("INSERT INTO verifier_workers(worker_id,trusted,member_id,backend,max_concurrency,capabilities,last_heartbeat_at)
            VALUES($1,1,'ada','lean',4,$2,100.)").bind(id).bind(caps.to_string()).execute(pool.pool()).await.unwrap();
    }
    let claim = |id: &str| ClaimVerificationJobRequest {
        caller_trusted: true,
        worker_id: id.into(),
        worker_member_id: Some("ada".into()),
        backend: "lean".into(),
        kinds: vec!["L1".into()],
        lease_ttl_seconds: 60.,
        now: 102.,
        ..Default::default()
    };
    for (node, imports, worker, misses, required, builds) in [
        (
            "math",
            vec!["Mathlib"],
            "math",
            vec!["none", "build"],
            vec!["Mathlib"],
            vec![],
        ),
        (
            "pinned",
            vec!["Main"],
            "build",
            vec!["math", "wrong"],
            vec![pin.as_str()],
            vec![pin.as_str()],
        ),
        (
            "combined",
            vec!["Statements", "Main", "Mathlib.Data.Nat", "Main"],
            "mixed",
            vec!["math", "wrong", "build"],
            vec![pin.as_str(), "Mathlib.Data.Nat", "Statements"],
            vec![pin.as_str()],
        ),
        (
            "inherited",
            vec![],
            "mixed",
            vec!["none", "math", "build", "wrong"],
            vec![pin.as_str(), "Mathlib"],
            vec![pin.as_str()],
        ),
        (
            "strict",
            vec!["Mathlib.X"],
            "pinned_math",
            vec!["math", "mixed"],
            vec![math_pin.as_str()],
            vec![math_pin.as_str()],
        ),
    ] {
        enqueue_native_proof(&pool, &repo, node, &imports).await;
        if node == "inherited" {
            let source: String =
                sqlx::query_scalar("SELECT source FROM verification_jobs WHERE node_id=$1")
                    .bind(node)
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert!(source.starts_with("import Main\nimport Mathlib\nsection"));
            assert!(source.contains("theorem goal (dep : (True))"));
        }
        for id in misses {
            assert!(
                repo.claim_verification_job(&claim(id))
                    .await
                    .unwrap()
                    .is_none(),
                "{id} claimed {node}"
            );
        }
        let job = repo
            .claim_verification_job(&claim(worker))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.node_id.as_deref(), Some(node));
        assert_eq!(job.required_imports, required);
        assert_eq!(job.required_modules, builds);
        assert!(!job.allowed_imports.iter().any(|name| name == "Unused"));
    }
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(pool.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn participant_shared_drafts_claims_unpinned_mathlib_and_rejects_extensions() {
    use serde_json::json;
    let Some(dsn) = test_dsn() else { return };
    let (pool, repo, schema) = native_queue(&dsn).await;
    let caps = json!({"participant_shared_drafts": true, "only_own": false, "modules": []});
    let checks = json!({
        "L1": {"ok": true, "due_at": 500.0},
        "L1_MATHLIB": {"ok": true, "due_at": 500.0},
    });
    sqlx::query(
        "INSERT INTO verifier_workers(worker_id,trusted,member_id,backend,max_concurrency,\
         capabilities,selfcheck_interval,selfcheck_state,last_heartbeat_at)
         VALUES('part_w',0,'member','lean',4,$1,60.0,$2,100.)",
    )
    .bind(caps.to_string())
    .bind(checks.to_string())
    .execute(pool.pool())
    .await
    .unwrap();

    for (node, author, imports) in [
        ("draft_ext", "contributor", vec!["Statements"]),
        ("draft_pin", "contributor", vec!["Mathlib.X"]),
        ("draft_mathlib", "contributor", vec!["Mathlib.Data.Nat"]),
    ] {
        sqlx::query(
            "INSERT INTO nodes(task_id,node_id,status,statement,imports)
             VALUES ('native',$1,'OPEN','True','[]')",
        )
        .bind(node)
        .execute(pool.pool())
        .await
        .unwrap();
        let lease = repo
            .claim_node(&ClaimNodeRequest {
                node_id: node.into(),
                agent_id: author.into(),
                member_key: author.into(),
                lease_ttl_seconds: 600.,
                initial_activity_ttl_seconds: 300.,
                now: 100.,
                ..Default::default()
            })
            .await
            .unwrap();
        let req_json = json!({"proof_body": "by trivial", "imports": imports}).to_string();
        let pub_job = repo
            .enqueue_verification_job(&EnqueueVerificationJobRequest {
                operation: "verify_draft".into(),
                node_id: node.into(),
                agent_id: author.into(),
                member_id: author.into(),
                authenticated_member: Some(author.into()),
                lease_epoch: Some(lease.lease_epoch),
                submission_id: Some(format!("sub_{node}")),
                explicit_submission: true,
                request_digest: format!("dig_{node}"),
                request_json: req_json,
                lease_ttl_seconds: 600.,
                now: 101.,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(pub_job.status, "RUNNING");
    }

    let claim = ClaimVerificationJobRequest {
        caller_trusted: false,
        drafts_only: true,
        participant_shared_drafts: true,
        worker_id: "part_w".into(),
        worker_member_id: Some("member".into()),
        backend: "lean".into(),
        kinds: vec!["L1".into()],
        lease_ttl_seconds: 60.,
        now: 102.,
        ..Default::default()
    };
    let claimed = repo
        .claim_verification_job(&claim)
        .await
        .unwrap()
        .expect("participant shared-drafts worker must claim unpinned Mathlib draft");
    assert_eq!(claimed.node_id.as_deref(), Some("draft_mathlib"));
    assert_eq!(claimed.required_imports, vec!["Mathlib.Data.Nat"]);

    // Extension (`Statements`) and pinned Mathlib build (`Mathlib.X@sha`) must stay unclaimed.
    assert!(
        repo.claim_verification_job(&claim).await.unwrap().is_none(),
        "participant shared-drafts worker must not claim extension or pinned draft jobs"
    );

    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(pool.pool())
        .await
        .unwrap();
}
