const T0: f64 = 1_700_500_000.0;

struct Cleanup {
    admin: PgPoolHandle,
    pool: PgPoolHandle,
    schema: String,
}

impl Cleanup {
    async fn finish(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}

async fn fixture(max_connections: u32) -> Option<(PgPoolHandle, PgRepositories, Cleanup)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        return None;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_br_{suffix}");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections,
        acquire_timeout: Duration::from_secs(15),
        statement_timeout: Some(Duration::from_secs(30)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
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
    let cleanup = Cleanup {
        admin,
        pool: pool.clone(),
        schema,
    };
    Some((pool, repo, cleanup))
}

struct BridgeRig {
    pool: PgPoolHandle,
    repo: PgRepositories,
    api: RecordingTrustedApi,
    bridge: Arc<ExternalVerifierBridge<PgRepositories>>,
    cleanup: Cleanup,
}

async fn rig() -> Option<BridgeRig> {
    rig_with_connections(8).await
}

async fn rig_with_connections(max_connections: u32) -> Option<BridgeRig> {
    let (pool, repo, cleanup) = fixture(max_connections).await?;
    let api = RecordingTrustedApi::new();
    let bridge = Arc::new(ExternalVerifierBridge::new(
        repo.clone(),
        Arc::new(api.clone()),
    ));
    Some(BridgeRig {
        pool,
        repo,
        api,
        bridge,
        cleanup,
    })
}

impl BridgeRig {
    async fn finish(self) {
        self.cleanup.finish().await;
    }

    async fn task(&self, task_id: &str) {
        sqlx::query(
            "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, allowed_imports, backend)
             VALUES ($1, 'Demo', 'theorem t : True', '[\"Mathlib\"]', '[\"Mathlib\"]', 'lean')",
        )
        .bind(task_id)
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    async fn open_node(&self, task_id: &str, node_id: &str) {
        sqlx::query(
            "INSERT INTO nodes(node_id, task_id, statement, imports, difficulty, status)
             VALUES ($1, $2, 'theorem t : True', '[\"Mathlib\"]', 'normal', 'OPEN')",
        )
        .bind(node_id)
        .bind(task_id)
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    async fn claim(
        &self,
        node_id: &str,
        agent_id: &str,
        member_key: &str,
        now: f64,
        ttl: f64,
    ) -> pm_domain::ClaimedNodeLease {
        self.repo
            .claim_node(
                &ClaimNodeRequest {
                    node_id: node_id.into(),
                    agent_id: agent_id.into(),
                    member_key: member_key.into(),
                    model_id: "test-model".into(),
                    model_family: "test".into(),
                    harness: "cli".into(),
                    harness_version: "1".into(),
                    lease_ttl_seconds: ttl,
                    initial_activity_ttl_seconds: ttl,
                    now,
                    ..Default::default()
                },
                &|_| false,
            )
            .await
            .unwrap()
    }

    async fn lease_activity(&self, node_id: &str) -> (f64, Option<f64>, f64, f64) {
        sqlx::query_as(
            "SELECT n.lease_expires_at, n.initial_activity_deadline_at, s.last_activity_at, s.active_seconds
             FROM nodes n JOIN contribution_sessions s USING (node_id, lease_epoch)
             WHERE n.node_id = $1 AND s.outcome = 'ACTIVE'",
        )
        .bind(node_id)
        .fetch_one(self.pool.pool())
        .await
        .unwrap()
    }

    async fn verify_attempts_used(&self, node_id: &str) -> i32 {
        sqlx::query_scalar("SELECT verify_attempts_used FROM nodes WHERE node_id = $1")
            .bind(node_id)
            .fetch_one(self.pool.pool())
            .await
            .unwrap()
    }

    async fn settle_job(&self, job_id: &str, result: &str, now: f64) {
        let job = self.repo.get_external_job(job_id).await.unwrap().unwrap();
        let settled = self
            .repo
            .complete_external_job(job_id, &job.verifier_request_json, result, false, now)
            .await
            .unwrap()
            .unwrap();
        assert!(!settled.pending);
        assert_eq!(settled.result_json.as_deref(), Some(result));
    }

    async fn job_count_for_node(&self, node_id: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM external_verification_jobs WHERE node_id = $1")
            .bind(node_id)
            .fetch_one(self.pool.pool())
            .await
            .unwrap()
    }

    fn mcp_service(&self) -> McpService<PgRepositories> {
        McpService::new(
            self.repo.clone(),
            McpConfig::default().with_external_verifier(self.bridge.clone()),
        )
    }
}
