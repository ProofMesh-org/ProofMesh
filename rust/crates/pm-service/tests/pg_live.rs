//! Phase 1 live snapshot, redaction, error propagation, projects-read auth,
//! solvability, health/notice contract, and compact inventory tests against real PG16.

use pm_data::{ClusterRepository, PgPoolConfig, PgPoolHandle, PgRepositories, PgSystemRepository};
use pm_domain::{DomainError, LiveInventoryCounts, RuntimeInfo, HOST_VERSION};
use pm_service::{
    auth::{AuthContext, AuthService, Credentials, ReadRoute, StaticMember, StaticTokenConfig},
    live::{snapshot_etag, tiers::TierConfig, LiveSections, LiveService},
    workbench::{TaskQuery, WorkbenchService},
    RuntimeSettingsService, ServiceRegistry,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

async fn run_pg<F, Fut>(f: F)
where
    F: FnOnce(PgPoolHandle, PgRepositories, PgPoolConfig) -> Fut + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    let Some(dsn) = test_dsn() else {
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_live_{suffix}");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let cfg = PgPoolConfig::new(dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            let pool = PgPoolHandle::connect(&cfg).await.unwrap();
            pm_data::apply_schema_migrations(
                &pool,
                &pm_data::load_schema_bundle().unwrap(),
                1_700_000_000.,
            )
            .await
            .unwrap();
            let repo = PgRepositories::new(pool.clone());
            f(pool.clone(), repo, cfg).await;
            pool.close().await;
        }))
        .await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

fn runtime_info() -> RuntimeInfo {
    RuntimeInfo {
        service: "ProofMesh".into(),
        version: HOST_VERSION.into(),
        api_mode: "headless".into(),
        database_backend: "postgresql".into(),
        backend: "lean".into(),
        verifier_mode: "remote".into(),
        public_dashboard: true,
        auth_required: true,
        github_login: true,
        endpoints: Default::default(),
    }
}

fn config() -> StaticTokenConfig {
    StaticTokenConfig {
        public_dashboard: true,
        github_login: true,
        host_token: Some("host-key".into()),
        members: [(
            "member-key".into(),
            StaticMember {
                member_id: "Ada".into(),
                roles: vec!["prover".into()],
            },
        )]
        .into(),
        ..Default::default()
    }
}

fn hash(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

fn member(role: &str, id: &str) -> AuthContext {
    AuthContext {
        primary_role: Some(role.into()),
        roles: [role.into()].into(),
        member_id: Some(id.into()),
        ..Default::default()
    }
}

async fn resolve(
    auth: &AuthService<PgRepositories>,
    key: &str,
) -> Result<AuthContext, DomainError> {
    auth.resolve_identity(Credentials::Bearer(key), 100.).await
}

type PgConn = sqlx::pool::PoolConnection<sqlx::Postgres>;

async fn acquire_sole_connection(cfg: &PgPoolConfig) -> (PgPoolHandle, PgConn) {
    let limited = PgPoolHandle::connect_lazy(&PgPoolConfig {
        max_connections: 1,
        acquire_timeout: Duration::from_millis(100),
        ..cfg.clone()
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let held = loop {
        match limited.pool().acquire().await {
            Ok(conn) => break conn,
            Err(sqlx::Error::PoolTimedOut) if Instant::now() < deadline => {}
            Err(e) => panic!("acquire the pool's only connection: {e}"),
        }
    };
    (limited, held)
}

#[tokio::test]
async fn live_task_solvability_requires_only_the_cluster_snapshot() {
    // Erase TaskRepository from the service's type so per-task reads cannot compile.
    fn cluster_only(db: PgRepositories) -> impl ClusterRepository {
        db
    }
    run_pg(|pool, repo, _| async move {
        sqlx::query(
            "INSERT INTO tasks \
             (task_id, module_name, frozen_statement, imports, backend, status, dispatch_enabled) \
             VALUES ('demo', 'Conjectures.Demo.EvenSumBound', 'True', '[]', 'lean', 'ACTIVE', 1)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO nodes (node_id, task_id, statement, imports, version, status) \
             VALUES ('leaf', 'demo', 'True', '[]', 1, 'OPEN')",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO negative_cache \
             (id, node_id, version, failure_class, strategy_fingerprint, tried_approach, \
              lean_error_digest, verifiable_fact, recommended_action, model_family, \
              compiler_fact, compiler_digest) \
             VALUES (17, 'leaf', 1, 'MISSING_HYPOTHESIS', '', '', '', '', '', '', '', '')",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        let svc = LiveService::new(
            cluster_only(repo),
            PgSystemRepository::new(pool, runtime_info()),
            &config(),
            Default::default(),
        );
        for public in [true, false] {
            let live = svc
                .cluster_live(&member("planner", "Bo"), 100., public, None, 10.)
                .await
                .unwrap();
            let solvability = &live.payload["tasks_summary"][0]["solvability"];
            assert_eq!(solvability["ready_open_nodes"], 1);
            if public {
                assert!(solvability.get("failure_history").is_none());
            } else {
                assert_eq!(solvability["failure_history"]["latest_failure_id"], 17);
            }
        }
    })
    .await;
}

#[tokio::test]
async fn live_snapshot_projects_presence_leases_outcomes_and_redacts_metadata() {
    run_pg(|pool, repo, _| async move {
        sqlx::query(
            "INSERT INTO verification_jobs \
             (job_id, kind, backend, status, job_class, source, created_at) \
             VALUES ('j-redact', 'L1', 'lean', 'DONE', 'SHORT', 'True', 90.)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO verification_attempts \
             (job_id, epoch, worker_id, member_id, wait_seconds, retry, expired) \
             VALUES ('j-redact', 1, 'online', 'member-key', 0.5, 0, 0)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tasks \
             (task_id, module_name, frozen_statement, imports, backend, status, tags, \
              dispatch_enabled) \
             VALUES ('demo', 'host-key + member-key', 'True', '[]', 'lean', 'ACTIVE', \
                     '[\"private tag\"]', 1)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        for (id, end) in [("expired", 100.), ("held", 200.)] {
            sqlx::query(
                "INSERT INTO nodes \
                 (node_id, task_id, statement, imports, status, claimed_by, lease_expires_at) \
                 VALUES ($1, 'demo', 'True', '[]', 'LEASED', 'Ada:private-slot', $2)",
            )
            .bind(id)
            .bind(end)
            .execute(pool.pool())
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO nodes \
             (node_id, task_id, statement, imports, status, contributor, difficulty, model_id) \
             VALUES ('finished', 'demo', 'True', '[]', 'VERIFIED', 'Ada', 'normal', 'unknown')",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        for (id, role, roles, time) in [
            ("Ada", "planner", r#"["planner","prover"]"#, 98.),
            ("Bo", "prover", r#"["prover"]"#, 90.),
            ("offline", "planner", r#"["planner"]"#, 89.),
        ] {
            sqlx::query(
                "INSERT INTO member_presence (member_key, role, roles, last_seen_at) \
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(id)
            .bind(role)
            .bind(roles)
            .bind(time)
            .execute(pool.pool())
            .await
            .unwrap();
        }
        let hw = json!({
            "collected_at": 99.,
            "cpu": {
                "model": "EPYC",
                "arch": "x86_64",
                "logical_cores": 32,
                "physical_cores": 16,
                "mhz": 2800.0
            },
            "memory": {
                "total_bytes": 64000000000u64,
                "available_bytes": 32000000000u64
            },
            "container": null,
            "cpu_throttle": null,
            "disk": {
                "total_bytes": 1000000000000u64,
                "free_bytes": 500000000000u64
            },
            "system": {
                "kernel": "6.8.0",
                "os": "Linux"
            }
        });
        for (id, seen) in [("online", 99.), ("stale", 9.)] {
            let member_id = (id == "online").then_some("Ada");
            let hardware = (id == "online").then(|| hw.to_string());
            let hardware_at = (id == "online").then_some(99.);
            sqlx::query(
                "INSERT INTO verifier_workers \
                 (worker_id, backend, max_concurrency, active_jobs, capabilities, \
                  last_heartbeat_at, member_id, hardware, hardware_at) \
                 VALUES ($1, 'lean', 3, 2, \
                         '{\"only_own\":true,\"secret\":\"capability data\"}', \
                         $2, $3, $4::jsonb, $5)",
            )
            .bind(id)
            .bind(seen)
            .bind(member_id)
            .bind(hardware)
            .bind(hardware_at)
            .execute(pool.pool())
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO verifications \
             (run_id, node_id, lease_epoch, tier, backend, ok, guard_ok, duration_ms, \
              lean_error_digest, verifiable_fact, compiler_checked) \
             VALUES (1, 'finished', 1, 'L1', 'lean', 1, 1, 500, '', '', 1)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO contribution_sessions \
             (task_id, node_id, lease_epoch, agent_id, member_key, started_at, \
              last_activity_at, ended_at, active_seconds, outcome) \
             VALUES ('demo', 'finished', 1, 'Ada:1', 'private-member-key', \
                     90., 98., 98., 120., 'VERIFIED')",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO host_maintenance (singleton, enabled, updated_at) \
             VALUES (1, 1, 0.) ON CONFLICT (singleton) DO UPDATE SET enabled = 1",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO global_notices \
             (id, publisher, request_key, audience, body, level, public, action, \
              created_at, starts_at) \
             VALUES (7, 'host', 'k7', 'agent', 'private schedule', 'info', 0, 'focus', 0., 0.)",
        )
        .execute(pool.pool())
        .await
        .unwrap();

        let svc = LiveService::new(
            repo,
            PgSystemRepository::new(pool.clone(), runtime_info()),
            &config(),
            Default::default(),
        );
        let snapshot = svc
            .cluster_live(&AuthContext::default(), 100., true, Some(80.), 10.)
            .await
            .unwrap();
        let board = svc.leaderboard(100., 10.).await.unwrap();
        assert_eq!(board["tasks_total"], 1);
        assert_eq!(
            board["members"],
            snapshot.payload["leaderboards"]["members"]
        );
        assert_eq!(
            board["scoring_formula"],
            snapshot.payload["leaderboards"]["scoring_formula"]
        );
        assert!(board["leaderboard_markdown"]
            .as_str()
            .unwrap()
            .contains("Ada | 6.00 pts"));
        for field in ["hardware", "verifiers", "recent_notes", "private-slot"] {
            assert!(!board.to_string().contains(field));
        }
        let badge = svc
            .cluster_live_sections(
                &AuthContext::default(),
                100.,
                true,
                Some(80.),
                10.,
                LiveSections::Online,
            )
            .await
            .unwrap();
        assert_eq!(
            badge.payload,
            json!({
                "online": {
                    "window_seconds": 10.0,
                    "total_nodes": snapshot.payload["online"]["total_nodes"]
                }
            })
        );
        for tasks_summary in [true, false] {
            for leaderboards in [true, false] {
                let sections = LiveSections::Dashboard {
                    tasks_summary,
                    leaderboards,
                };
                let slim = svc
                    .cluster_live_sections(
                        &AuthContext::default(),
                        100.,
                        true,
                        Some(80.),
                        10.,
                        sections,
                    )
                    .await
                    .unwrap();
                let mut expected = snapshot.payload.clone();
                let fields = expected.as_object_mut().unwrap();
                if !tasks_summary {
                    fields.remove("tasks_summary");
                }
                if !leaderboards {
                    fields.remove("leaderboards");
                }
                assert_eq!(slim.payload, expected);
                assert_eq!(slim.etag == snapshot.etag, tasks_summary && leaderboards);
            }
        }
        let p = &snapshot.payload;
        assert_eq!(p["maintenance"], true);
        assert_eq!(p["schedule"]["mode"], "focus");
        assert_eq!(
            p["online"]["role_counts"],
            json!({"planner": 1, "prover": 1, "verifier": 1, "researcher": 0})
        );
        assert_eq!(p["online"]["total_nodes"], 3);
        assert_eq!(p["online"]["provers"]["active_leased_nodes"], 1);
        assert_eq!(p["online"]["verifiers"]["busy_slots"], 2);
        assert_eq!(p["online"]["verifiers"]["total_slots"], 3);
        for (field, value) in [
            ("open_nodes", 1),
            ("leased_nodes", 1),
            ("verified_leaves", 1),
            ("tasks_active", 1),
        ] {
            assert_eq!(p["outcomes"][field], value);
        }
        assert_eq!(p["runtime"]["total_active_minutes"], 2.);
        assert_eq!(p["runtime"]["verify_pass_rate_pct"], 100.);
        assert_eq!(
            p["recent_activity"]["recent_verifications"][0].get("created_at"),
            None
        );
        assert!(p["recent_activity"]["recent_verifications"][0]
            .get("lean_error_digest")
            .is_none());
        assert_eq!(
            p["recent_activity"]["recent_completions"][0]["node_id"],
            "finished"
        );
        assert_eq!(
            p["tasks_summary"][0]["module_name"],
            "[redacted] + [redacted]"
        );
        for private in [
            "host-key",
            "member-key",
            "private tag",
            "private-slot",
            "private schedule",
            "capability data",
            "EPYC",
            "\"hardware\"",
            "\"hardware_at\"",
            "member_key",
            "claimed_by",
        ] {
            assert!(
                !p.to_string().contains(private),
                "public snapshot contained {private}"
            );
        }
        let public_worker = p["leaderboards"]["verifiers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["member_id"] == "Ada")
            .unwrap();
        assert!(public_worker.get("hardware").is_none());
        assert!(public_worker.get("hardware_at").is_none());
        // Public leaderboard rows must not carry raw worker_id (#482 redaction contract).
        assert!(public_worker.get("worker_id").is_none());

        let private = svc
            .cluster_live(&member("planner", "Bo"), 100., false, Some(80.), 10.)
            .await
            .unwrap();
        assert_ne!(private.etag, snapshot.etag);
        assert_eq!(
            private.payload["tasks_summary"][0]["tags"],
            json!(["private tag"])
        );
        let private_worker = private.payload["leaderboards"]["verifiers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["worker_id"] == "online")
            .unwrap();
        assert!(private_worker.get("hardware").is_none());
        let unbound = AuthContext {
            member_id: None,
            ..member("prover", "unused")
        };
        let unbound_snapshot = svc
            .cluster_live(&unbound, 100., false, Some(80.), 10.)
            .await
            .unwrap();
        let unowned_worker = unbound_snapshot.payload["leaderboards"]["verifiers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["worker_id"] == "stale")
            .unwrap();
        assert!(unowned_worker.get("hardware").is_none());
        assert!(unowned_worker.get("hardware_at").is_none());
        let named_all = svc
            .cluster_live(&member("prover", "all"), 100., false, Some(80.), 10.)
            .await
            .unwrap();
        for worker in named_all.payload["leaderboards"]["verifiers"]
            .as_array()
            .unwrap()
        {
            assert!(worker.get("hardware").is_none());
            assert!(worker.get("hardware_at").is_none());
        }
        let admin = svc
            .cluster_live(&member("admin", "ops"), 100., false, Some(80.), 10.)
            .await
            .unwrap();
        let admin_worker = admin.payload["leaderboards"]["verifiers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["worker_id"] == "online")
            .unwrap();
        assert_eq!(admin_worker["hardware"]["cpu"]["model"], "EPYC");
        assert_eq!(admin_worker["hardware_at"], 99.);
        let host_operator = AuthContext {
            primary_role: Some("planner".into()),
            roles: ["planner".into()].into(),
            ..Default::default()
        };
        let operator = svc
            .cluster_live(&host_operator, 100., false, Some(80.), 10.)
            .await
            .unwrap();
        let operator_worker = operator.payload["leaderboards"]["verifiers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["worker_id"] == "online")
            .unwrap();
        assert_eq!(operator_worker["hardware"]["cpu"]["model"], "EPYC");
        let ada = svc
            .cluster_live(&member("prover", "Ada"), 100., false, Some(80.), 10.)
            .await
            .unwrap();
        let ada_worker = ada.payload["leaderboards"]["verifiers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["worker_id"] == "online")
            .unwrap();
        assert_eq!(ada_worker["hardware"]["cpu"]["logical_cores"], 32);
        let verifier = svc
            .cluster_live(
                &member("trusted_verifier", "V"),
                100.,
                false,
                Some(80.),
                10.,
            )
            .await
            .unwrap();
        assert_eq!(verifier.etag, snapshot.etag);

        sqlx::query("UPDATE member_presence SET last_seen_at = 99. WHERE member_key = 'Ada'")
            .execute(pool.pool())
            .await
            .unwrap();
        sqlx::query(
            "UPDATE verifier_workers SET last_heartbeat_at = 100. WHERE worker_id = 'online'",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        let stable = svc
            .cluster_live(&AuthContext::default(), 100.5, true, Some(80.), 11.)
            .await
            .unwrap();
        // Compare using the same online window (which is itself part of the payload).
        let baseline = svc
            .cluster_live(&AuthContext::default(), 100., true, Some(80.), 11.)
            .await
            .unwrap();
        assert_ne!(baseline.etag, stable.etag); // offline planner crosses the presence cutoff
        let same = svc
            .cluster_live(&AuthContext::default(), 100.1, true, Some(80.), 11.)
            .await
            .unwrap();
        assert_eq!(same.etag, stable.etag);
        sqlx::query(
            "INSERT INTO tasks \
             (task_id, module_name, frozen_statement, imports, backend, status, dispatch_enabled) \
             VALUES ('another', 'Conjectures.Demo.EvenSumBound', 'True', '[]', 'lean', \
                     'ACTIVE', 1)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        assert_ne!(
            svc.cluster_live(&AuthContext::default(), 100.5, true, Some(80.), 11.)
                .await
                .unwrap()
                .etag,
            stable.etag
        );
    })
    .await;
}

#[tokio::test]
async fn public_live_alerts_aggregate_operator_identifiers() {
    run_pg(|pool, repo, _| async move {
        sqlx::query(
            "INSERT INTO tasks \
             (task_id, module_name, frozen_statement, imports, backend, status, dispatch_enabled) \
             VALUES ('demo', 'Conjectures.Demo.EvenSumBound', 'True', '[]', 'lean', 'ACTIVE', 1)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO verifier_workers \
             (worker_id, backend, worker_version, max_concurrency, active_jobs, \
              capabilities, last_heartbeat_at) \
             VALUES ('w-482-outdated', 'lean', '2.0.0', 1, 0, '{}', 99.)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        // #482 review: telemetry groups carry raw worker_ids as JSON keys
        // (verification_attempts.worker_id); seed the real leak path so the
        // whole-payload assertion below covers queue_metrics.by_worker.
        sqlx::query(
            "INSERT INTO verification_jobs \
             (job_id, kind, backend, status, job_class, source, created_at) \
             VALUES ('j-482', 'L1', 'lean', 'DONE', 'SHORT', 'True', 90.)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO verification_attempts \
             (job_id, epoch, worker_id, member_id, wait_seconds, retry, expired) \
             VALUES ('j-482', 1, 'w-482-outdated', NULL, 0.5, 0, 0)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO nodes \
             (node_id, task_id, statement, imports, status, lease_expires_at) \
             VALUES ('n-482-lease', 'demo', 'True', '[]', 'LEASED', 110.)",
        )
        .execute(pool.pool())
        .await
        .unwrap();

        let svc = LiveService::new(
            repo,
            PgSystemRepository::new(pool, runtime_info()),
            &config(),
            Default::default(),
        );
        let public = svc
            .cluster_live(&AuthContext::default(), 100., true, Some(80.), 10.)
            .await
            .unwrap();
        let alerts = public.payload["alerts"].as_array().unwrap();
        let outdated = alerts
            .iter()
            .find(|a| a["code"] == "WORKER_OUTDATED")
            .expect("outdated worker alert");
        let message = outdated["message"].as_str().unwrap();
        assert!(
            !message.contains("w-482-outdated"),
            "public alert must not carry the worker host key"
        );
        assert!(
            message.contains("1 个节点"),
            "public alert keeps the aggregate count"
        );
        let expiring = alerts
            .iter()
            .find(|a| a["code"] == "EXPIRING_LEASES")
            .expect("expiring lease alert");
        assert!(
            !expiring["message"]
                .as_str()
                .unwrap()
                .contains("n-482-lease"),
            "public alert must not carry internal node ids"
        );
        // #482: the full public payload must not carry raw worker identifiers anywhere.
        assert!(
            !public.payload.to_string().contains("w-482-outdated"),
            "public payload must not carry the worker id anywhere"
        );
        let public_board = public.payload["leaderboards"]["verifiers"]
            .as_array()
            .unwrap();
        assert!(
            !public_board.is_empty(),
            "public verifier board stays available"
        );
        assert!(
            public_board.iter().all(|w| w.get("worker_id").is_none()),
            "public verifier rows must not carry raw worker_id"
        );
        assert!(
            public_board.iter().all(|w| w.get("status").is_some()),
            "public verifier rows keep operational status"
        );
        // queue_metrics.by_worker keys are raw worker_ids: the public projection
        // drops the dimension entirely.
        assert!(
            public.payload["online"]["verifiers"]["queue_metrics"]["by_worker"]
                .as_object()
                .unwrap()
                .is_empty(),
            "public queue_metrics must not carry the by_worker dimension"
        );
        let private = svc
            .cluster_live(&member("planner", "Bo"), 100., false, Some(80.), 10.)
            .await
            .unwrap();
        let private_alerts = private.payload["alerts"].as_array().unwrap();
        let private_outdated = private_alerts
            .iter()
            .find(|a| a["code"] == "WORKER_OUTDATED")
            .unwrap();
        assert!(
            private_outdated["message"]
                .as_str()
                .unwrap()
                .contains("w-482-outdated"),
            "private view keeps the operator action list"
        );
        // The private view keeps the full by_worker telemetry.
        assert_eq!(
            private.payload["online"]["verifiers"]["queue_metrics"]["by_worker"]
                .as_object()
                .unwrap()
                .get("w-482-outdated")
                .unwrap()["samples"],
            1,
            "private view keeps the full by_worker telemetry"
        );
    })
    .await;
}

#[test]
fn etag_matches_python_and_ignores_only_poll_fields() {
    let mut p = json!({
        "runtime": {"server_time": 10., "uptime_seconds": 2},
        "online": {
            "planners": {"members": [{"last_seen_at": 10, "last_action": "view"}]},
            "provers": {"members": [{"last_seen_at": 10, "last_action": "claim"}]},
            "verifiers": {
                "workers": [{"last_heartbeat_at": 10}],
                "queued": {"count": 1, "age": 5}
            }
        },
        "name": "算",
        "fraction": 0.00001
    });
    let etag = snapshot_etag(&p, true);
    assert_eq!(
        etag,
        "W/\"53087f805e7c5ac76cdb0b87314a08bee9665d8cf8e6ece5fdfc86380382aa9c\""
    );
    p["runtime"]["server_time"] = json!(11);
    p["runtime"]["uptime_seconds"] = json!(3);
    p["online"]["planners"]["members"][0] = json!({"last_seen_at": 11, "last_action": "another"});
    p["online"]["provers"]["members"][0]["last_seen_at"] = json!(11);
    p["online"]["verifiers"]["workers"][0]["last_heartbeat_at"] = json!(11);
    p["online"]["verifiers"]["queued"]["age"] = json!(8);
    assert_eq!(snapshot_etag(&p, true), etag);
    assert_ne!(snapshot_etag(&p, false), etag);
    p["online"]["provers"]["members"][0]["last_action"] = json!("submit");
    assert_ne!(snapshot_etag(&p, true), etag);
}

#[tokio::test]
async fn storage_errors_preserve_domain_categories() {
    run_pg(|pool, repo, cfg| async move {
        let (limited, held) = acquire_sole_connection(&cfg).await;
        let limited_registry = ServiceRegistry::new(
            PgRepositories::new(limited.clone()),
            PgSystemRepository::new(limited.clone(), runtime_info()),
            config(),
            Default::default(),
        );
        assert!(matches!(
            limited_registry
                .live
                .cluster_live(&AuthContext::default(), 100., true, None, 30.)
                .await,
            Err(DomainError::ServiceUnavailable(_))
        ));
        drop(held);
        limited.close().await;

        let settings = RuntimeSettingsService::new(repo.clone());
        settings.save_setting_cas("demo", 0, "{}").await.unwrap();
        assert!(matches!(
            settings.save_setting_cas("demo", 0, "{}").await,
            Err(DomainError::Conflict(_))
        ));

        let registry = ServiceRegistry::new(
            repo,
            PgSystemRepository::new(pool.clone(), runtime_info()),
            config(),
            Default::default(),
        );
        sqlx::query(
            "INSERT INTO tasks \
             (task_id, module_name, frozen_statement, imports, backend, tags) \
             VALUES ('corrupt', 'Demo', 'True', '[]', 'lean', 'not-json')",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        assert!(matches!(
            registry
                .workbench
                .list_tasks(&member("admin", "Ada"), 100., Default::default())
                .await,
            Err(DomainError::Internal(_))
        ));

        sqlx::query("INSERT INTO github_policy (singleton, legacy_deadline) VALUES (1, 200.)")
            .execute(pool.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO github_members (github_id, login, member_id, roles, joined_at) \
             VALUES (1, 'ada', 'Ada', 'not-json', 1.)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        assert!(matches!(
            resolve(&registry.auth, "member-key").await,
            Err(DomainError::Internal(_))
        ));
    })
    .await;
}

#[tokio::test]
async fn public_route_fallback_does_not_authorize_private_requests() {
    run_pg(|_, repo, _| async move {
        let svc = AuthService::new(repo, config());
        let public = svc
            .authorize(Credentials::Bearer("unknown"), ReadRoute::ModelTiers, 100.)
            .await
            .unwrap();
        assert!(!public.authenticated());
        assert!(matches!(
            svc.authorize(Credentials::Bearer("unknown"), ReadRoute::PrivateLive, 100.)
                .await,
            Err(DomainError::Unauthorized(_))
        ));
        assert!(matches!(
            svc.authorize(
                Credentials::Bearer("pmx_example"),
                ReadRoute::ModelTiers,
                100.
            )
            .await,
            Err(DomainError::Forbidden(_))
        ));
    })
    .await;
}

#[tokio::test]
async fn projects_read_allows_anonymous_and_unbound_web_only() {
    run_pg(|pool, repo, _| async move {
        for (github_id, login, member_id, roles) in [
            (1_i64, "ada", "Ada", r#"["prover"]"#),
            (2, "vera", "Vera", r#"["verifier"]"#),
            (3, "removed", "Removed", "[]"),
        ] {
            sqlx::query(
                "INSERT INTO github_members (github_id, login, member_id, roles, joined_at) \
                 VALUES ($1, $2, $3, $4, 1.)",
            )
            .bind(github_id)
            .bind(login)
            .bind(member_id)
            .bind(roles)
            .execute(pool.pool())
            .await
            .unwrap();
        }
        for (key, github_id, expires_at) in [
            ("pm_web_unbound", 99_i64, 200.),
            ("pm_web_bound", 1, 200.),
            ("pm_web_verifier", 2, 200.),
            ("pm_web_removed", 3, 200.),
            ("pm_web_expired", 99, 50.),
        ] {
            sqlx::query(
                "INSERT INTO github_sessions (session_hash, github_id, login, expires_at) \
                 VALUES ($1, $2, 'user', $3)",
            )
            .bind(hash(key))
            .bind(github_id)
            .bind(expires_at)
            .execute(pool.pool())
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO prover_instances \
             (member_id, slot, agent_id, enabled, session_hash, issuer_hash, last_seen_at) \
             VALUES ('Ada', 1, 'Ada:1', 1, $1, $2, 90.)",
        )
        .bind(hash("pm_inst_live"))
        .bind(hash("member-key"))
        .execute(pool.pool())
        .await
        .unwrap();

        let mut cfg = config();
        cfg.members.insert(
            "verifier-key".into(),
            StaticMember {
                member_id: "Vera".into(),
                roles: vec!["verifier".into()],
            },
        );
        let svc = AuthService::new(repo.clone(), cfg);

        let anon = svc
            .authorize(Credentials::Anonymous, ReadRoute::ProjectsRead, 100.)
            .await
            .unwrap();
        assert!(!anon.authenticated() && anon.member_id.is_none());

        // Anonymous browsing on ProjectsRead works even when public_dashboard is false.
        let closed = AuthService::new(repo, StaticTokenConfig::default());
        let anon_closed = closed
            .authorize(Credentials::Anonymous, ReadRoute::ProjectsRead, 100.)
            .await
            .unwrap();
        assert!(!anon_closed.authenticated() && anon_closed.member_id.is_none());

        let unbound = svc
            .authorize(
                Credentials::Bearer("pm_web_unbound"),
                ReadRoute::ProjectsRead,
                100.,
            )
            .await
            .unwrap();
        assert!(!unbound.authenticated() && unbound.member_id.is_none());
        let denied = svc
            .authorize(
                Credentials::Bearer("pm_web_unbound"),
                ReadRoute::Tasks,
                100.,
            )
            .await;
        assert!(matches!(denied, Err(DomainError::Unauthorized(_))));

        let bound = svc
            .authorize(
                Credentials::Bearer("pm_web_bound"),
                ReadRoute::ProjectsRead,
                100.,
            )
            .await
            .unwrap();
        assert_eq!(bound.member_id.as_deref(), Some("Ada"));

        let static_member = svc
            .authorize(
                Credentials::Bearer("member-key"),
                ReadRoute::ProjectsRead,
                100.,
            )
            .await
            .unwrap();
        assert_eq!(static_member.member_id.as_deref(), Some("Ada"));

        for bad in [
            "unknown",
            "pm_dev_missing",
            "pm_web_removed",
            "pm_web_expired",
            "pm_web_missing",
        ] {
            let res = svc
                .authorize(Credentials::Bearer(bad), ReadRoute::ProjectsRead, 100.)
                .await;
            assert!(
                matches!(res, Err(DomainError::Unauthorized(_))),
                "expected 401 for {bad}"
            );
        }

        for key in [
            "host-key",
            "pmx_example",
            "pm_inst_live",
            "verifier-key",
            "pm_web_verifier",
        ] {
            let res = svc
                .authorize(Credentials::Bearer(key), ReadRoute::ProjectsRead, 100.)
                .await;
            assert!(
                matches!(res, Err(DomainError::Forbidden(_))),
                "expected 403 for {key}"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn dependency_and_pause_state_limit_ready_open_nodes() {
    run_pg(|pool, repo, _| async move {
        sqlx::query(
            "INSERT INTO tasks \
             (task_id, module_name, frozen_statement, imports, backend, status, dispatch_enabled) \
             VALUES ('dependencies', 'Conjectures.Demo.EvenSumBound', 'True', '[]', 'lean', \
                     'ACTIVE', 1)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO nodes \
             (node_id, task_id, statement, imports, depends_on, status, dispatch_paused) \
             VALUES ('waiting', 'dependencies', 'True', '[]', '[\"dependency\"]', 'OPEN', 0), \
                    ('dependency', 'dependencies', 'True', '[]', '[]', 'NEEDS_REPLAN', 0), \
                    ('paused', 'dependencies', 'True', '[]', '[]', 'OPEN', 1)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        let svc = WorkbenchService::new(repo, TierConfig::default());
        let ctx = member("prover", "Ada");
        let before = svc
            .list_tasks(&ctx, 100., Default::default())
            .await
            .unwrap();
        assert_eq!(before[0]["open_nodes"], 1);
        assert_eq!(before[0]["needs_replan_nodes"], 1);
        assert_eq!(before[0]["paused_count"], 1);
        let overview = svc
            .get_task_overview(&ctx, 100., "dependencies")
            .await
            .unwrap();
        let paused = overview["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["node_id"] == "paused")
            .unwrap();
        assert_eq!(paused["status"], "OPEN");
        assert_eq!(paused["dispatch_paused"], true);
        assert_eq!(before[0]["solvability"]["ready_open_nodes"], 0);
        sqlx::query("UPDATE nodes SET status = 'DECOMPOSED' WHERE node_id = 'dependency'")
            .execute(pool.pool())
            .await
            .unwrap();
        let after = svc
            .list_tasks(
                &ctx,
                100.,
                TaskQuery {
                    ready_only: true,
                    managed_only: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(after[0]["solvability"]["ready_open_nodes"], 1);
    })
    .await;
}

#[tokio::test]
async fn health_and_notice_query_contract() {
    run_pg(|pool, repo, cfg| async move {
        let svc = LiveService::new(
            repo,
            PgSystemRepository::new(pool, runtime_info()),
            &config(),
            Default::default(),
        );
        let anonymous = AuthContext::default();
        let reader = member("prover", "Ada");
        assert!(matches!(
            svc.health_for(&anonymous).await,
            Err(DomainError::Unauthorized(_))
        ));
        let health = svc.health_for(&reader).await.unwrap();
        assert_eq!(health["api_mode"], "headless");
        assert_eq!(health["database_backend"], "postgresql");

        let (limited, held) = acquire_sole_connection(&cfg).await;
        let limited_svc = LiveService::new(
            PgRepositories::new(limited.clone()),
            PgSystemRepository::new(limited.clone(), runtime_info()),
            &config(),
            Default::default(),
        );
        assert!(matches!(
            limited_svc.health_for(&reader).await,
            Err(DomainError::ServiceUnavailable(_))
        ));
        drop(held);
        limited.close().await;

        for (after, unread) in [(Some("-1"), None), (None, Some("invalid"))] {
            assert!(matches!(
                svc.notice_page(&anonymous, 100., true, after, unread).await,
                Err(DomainError::BadRequest(_))
            ));
        }
        let page = svc
            .notice_page(&reader, 100., true, Some("42"), Some("1"))
            .await
            .unwrap();
        assert_eq!(page, json!({"notices": [], "next_cursor": 42}));
    })
    .await;
}

#[tokio::test]
async fn compact_inventory_preserves_the_dashboard_and_ignores_client_counts() {
    run_pg(|pool, repo, _| async move {
        sqlx::query(
            "INSERT INTO verifier_workers \
             (worker_id, backend, trusted, last_heartbeat_at, max_concurrency, capabilities) \
             VALUES ('demo', 'lean', 1, 98., 3, '{}')",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        let svc = LiveService::new(
            repo.clone(),
            PgSystemRepository::new(pool.clone(), runtime_info()),
            &config(),
            Default::default(),
        );
        let who = member("planner", "Bo");
        for (modules, l2) in [(0, 0), (2, 0), (0, 3), (1, 2)] {
            let baseline_caps = json!({
                "toolchain": "lean",
                "kinds": ["L1", "L2", "AXIOMS"],
                "protocol_version": 1,
                "modules": vec!["Mathlib"; modules],
                "l2_modules": vec!["Std"; l2],
                "module_builds": {"Mathlib": "v1"},
                "cached_overlays": (0..11).collect::<Vec<_>>(),
                "module_count": 999,
                "l2_module_count": 999,
                "cached_overlay_count": 999
            });
            // Exceed the 4096-byte LiveCache compaction threshold via module_builds,
            // which LiveCache strips while preserving LiveInventoryCounts.
            let mut compact_caps = baseline_caps.clone();
            compact_caps["module_builds"]["padding"] = json!("x".repeat(5000));

            sqlx::query("UPDATE verifier_workers SET capabilities = $1 WHERE worker_id = 'demo'")
                .bind(baseline_caps.to_string())
                .execute(pool.pool())
                .await
                .unwrap();
            let raw_inline = repo.live_projection(100., 10., false).await.unwrap();
            assert!(raw_inline.verifiers[0].live_inventory.is_none());
            let raw_public = svc
                .cluster_live(&who, 100., true, None, 10.)
                .await
                .unwrap();
            let raw_private = svc
                .cluster_live(&who, 100., false, None, 10.)
                .await
                .unwrap();

            sqlx::query("UPDATE verifier_workers SET capabilities = $1 WHERE worker_id = 'demo'")
                .bind(compact_caps.to_string())
                .execute(pool.pool())
                .await
                .unwrap();
            let compacted = repo.live_projection(100., 10., false).await.unwrap();
            assert_eq!(
                compacted.verifiers[0].live_inventory,
                Some(LiveInventoryCounts::from_capabilities(&baseline_caps))
            );
            let reduced_public = svc
                .cluster_live(&who, 100., true, None, 10.)
                .await
                .unwrap();
            let reduced_private = svc
                .cluster_live(&who, 100., false, None, 10.)
                .await
                .unwrap();

            for (public, raw, reduced) in [
                (true, raw_public, reduced_public),
                (false, raw_private, reduced_private),
            ] {
                assert_eq!(raw.etag, reduced.etag);
                assert_eq!(
                    serde_json::to_vec(&raw.payload).unwrap(),
                    serde_json::to_vec(&reduced.payload).unwrap()
                );
                let row = &reduced.payload["leaderboards"]["verifiers"][0];
                if public {
                    assert!(row.get("cached_overlays").is_none());
                } else {
                    assert_eq!(row["module_count"], modules);
                    assert_eq!(row["l2_module_count"], l2);
                    assert_eq!(row["cached_overlay_count"], 11);
                    assert_eq!(row["cached_overlays"], json!([0, 1, 2, 3, 4, 5, 6, 7]));
                }
            }
        }
    })
    .await;
}
