//! Planner write, runtime settings, and admin settings service tests against
//! real PostgreSQL 16 (`PgRepositories`).

use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::*;
use pm_service::{AdminSettingsService, PlannerWriteService, RuntimeSettingsService};

const PLANNER_CAN_CREATE_TASKS: &str = "planner_can_create_tasks";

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

async fn fixture() -> Option<(PgPoolHandle, PgRepositories, Cleanup)> {
    let dsn = test_dsn()?;
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_planner_svc_{suffix}");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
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

#[tokio::test]
async fn runtime_settings_and_goldbach_policy_cas_match_python() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = RuntimeSettingsService::new(repo);

    let s1 = svc
        .save_setting_cas("pool", 0, r#"{"focus_limit":5,"ids":["L-g-1","L-g-2"]}"#)
        .await
        .unwrap();
    assert_eq!(s1.version, 1);

    // Stale version rejected with Conflict
    let stale = svc
        .save_setting_cas("pool", 0, r#"{"focus_limit":2,"ids":[]}"#)
        .await
        .unwrap_err();
    assert!(matches!(stale, DomainError::Conflict(_)));

    let snap = svc.goldbach_policy_snapshot(3).await.unwrap();
    assert!(snap.registered);
    assert_eq!(snap.pool_version, 1);
    assert_eq!(snap.default.focus_limit, 5);
    assert_eq!(snap.candidates, vec!["L-g-1", "L-g-2"]);
    assert!(!snap.overridden);

    // Registered pool rejects out-of-pool task_ids
    let out_of_pool = svc
        .update_goldbach_policy(
            &snap.value,
            Some(snap.version),
            Some(&GoldbachPolicyValue {
                enabled: true,
                focus_limit: 4,
                mode: "manual".into(),
                task_ids: vec!["L-unknown-999".into()],
            }),
        )
        .await
        .unwrap_err();
    assert!(matches!(out_of_pool, DomainError::BadRequest(_)));

    // Enabled manual mode rejects empty task_ids
    let empty_manual = svc
        .update_goldbach_policy(
            &snap.value,
            Some(snap.version),
            Some(&GoldbachPolicyValue {
                enabled: true,
                focus_limit: 4,
                mode: "manual".into(),
                task_ids: vec![],
            }),
        )
        .await
        .unwrap_err();
    assert!(matches!(empty_manual, DomainError::BadRequest(_)));

    let updated = svc
        .update_goldbach_policy(
            &snap.value,
            Some(snap.version),
            Some(&GoldbachPolicyValue {
                enabled: true,
                focus_limit: 4,
                mode: "manual".into(),
                task_ids: vec!["L-g-1".into()],
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated.version, 1);
    assert!(updated.overridden);
    assert_eq!(updated.value.mode, "manual");
    assert_eq!(updated.value.focus_limit, 4);
    cleanup.finish().await;
}

#[tokio::test]
async fn restored_admin_setting_retains_version_across_recreation() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = AdminSettingsService::new(repo.clone(), true);
    let key = PLANNER_CAN_CREATE_TASKS;
    let initial = svc.set(key, 0, &serde_json::Value::Null).await.unwrap();
    assert_eq!(initial.version, 0);
    let first = svc.set(key, 0, &false.into()).await.unwrap();
    let restored = svc
        .set(key, first.version, &serde_json::Value::Null)
        .await
        .unwrap();
    assert!(restored.value && !restored.overridden);
    assert_eq!(
        svc.set(key, restored.version, &serde_json::Value::Null)
            .await
            .unwrap(),
        restored
    );
    let restarted = AdminSettingsService::new(repo, false);
    assert!(!restarted.planner_permission().await.unwrap().value);
    let replacement = restarted
        .set(key, restored.version, &true.into())
        .await
        .unwrap();
    for value in [false.into(), serde_json::Value::Null] {
        assert!(matches!(
            restarted.set(key, first.version, &value).await,
            Err(DomainError::Conflict(_))
        ));
    }
    assert_eq!(restarted.planner_permission().await.unwrap(), replacement);
    cleanup.finish().await;
}

#[tokio::test]
async fn planner_write_lifecycle_enforces_rbac_atomicity_and_cas() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = PlannerWriteService::new(repo);
    let alice = PlannerActor {
        role: "planner".into(),
        member_id: Some("Alice".into()),
    };
    let bob = PlannerActor {
        role: "planner".into(),
        member_id: Some("Bob".into()),
    };
    let outsider = PlannerActor {
        role: "planner".into(),
        member_id: Some("Eve".into()),
    };
    let admin = PlannerActor {
        role: "admin".into(),
        member_id: Some("Root".into()),
    };

    // Invalid backend & import rejected on create_task
    assert!(matches!(
        svc.create_task(
            &alice,
            CreateTaskInput {
                task_id: "L-bad-1".into(),
                root_node_id: "r_bad".into(),
                module_name: "Conjectures.Demo.Bad".into(),
                frozen_statement: "theorem t : True := by trivial".into(),
                imports: vec!["bad import!".into()],
                backend: "lean".into(),
                allowed_imports: None,
                shared_prelude: String::new(),
                owner_planner: None,
                co_planners: vec![],
                priority: 10,
                tags: vec![],
                dispatch_enabled: true,
                catalogue_paused: None,
            },
        )
        .await
        .unwrap_err(),
        DomainError::BadRequest(_)
    ));
    assert!(matches!(
        svc.create_task(
            &alice,
            CreateTaskInput {
                task_id: "L-bad-2".into(),
                root_node_id: "r_bad2".into(),
                module_name: "Conjectures.Demo.Bad".into(),
                frozen_statement: "theorem t : True := by trivial".into(),
                imports: vec!["Mathlib".into()],
                backend: "coq".into(),
                allowed_imports: None,
                shared_prelude: String::new(),
                owner_planner: None,
                co_planners: vec![],
                priority: 10,
                tags: vec![],
                dispatch_enabled: true,
                catalogue_paused: None,
            },
        )
        .await
        .unwrap_err(),
        DomainError::BadRequest(_)
    ));

    let created = svc
        .create_task(
            &alice,
            CreateTaskInput {
                task_id: "L-goldbach-1".into(),
                root_node_id: "root_1".into(),
                module_name: "Conjectures.Demo.Test".into(),
                frozen_statement: "theorem t : True := by sorry".into(),
                imports: vec!["Mathlib".into()],
                backend: "lean".into(),
                allowed_imports: None,
                shared_prelude: String::new(),
                owner_planner: None,
                co_planners: vec!["Bob".into()],
                priority: 20,
                tags: vec!["demo".into()],
                dispatch_enabled: true,
                catalogue_paused: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(created.owner_planner.as_deref(), Some("Alice"));

    // Co-planner Bob has full mathematical task management authority (including membership)
    let pol_co = svc
        .update_task_policy(
            &bob,
            UpdateTaskPolicyInput {
                task_id: "L-goldbach-1".into(),
                co_planners: Some(vec!["Bob".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(pol_co.co_planners, vec!["Bob"]);

    // Prover cannot manage task policy
    let prover_actor = PlannerActor {
        role: "prover".into(),
        member_id: Some("Charlie".into()),
    };
    assert!(matches!(
        svc.update_task_policy(
            &prover_actor,
            UpdateTaskPolicyInput {
                task_id: "L-goldbach-1".into(),
                co_planners: Some(vec![]),
                ..Default::default()
            },
        )
        .await
        .unwrap_err(),
        DomainError::Forbidden(_)
    ));
    // Admin sets catalogue_paused=true
    let pol = svc
        .update_task_policy(
            &admin,
            UpdateTaskPolicyInput {
                task_id: "L-goldbach-1".into(),
                priority: Some(50),
                tags: Some(vec!["demo".into(), "hot".into()]),
                expected_tags: Some(vec!["demo".into()]),
                catalogue_paused: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(pol.priority, 50);
    assert_eq!(pol.tags, vec!["demo", "hot", CATALOGUE_PAUSE_TAG]);

    // Planner updating ordinary tags preserves catalogue_paused atomically inside write tx
    let pol2 = svc
        .update_task_policy(
            &bob,
            UpdateTaskPolicyInput {
                task_id: "L-goldbach-1".into(),
                tags: Some(vec!["demo".into(), "refined".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(pol2.tags, vec!["demo", "refined", CATALOGUE_PAUSE_TAG]);

    // Partial set_node_routing preserves untouched columns
    let r1 = svc
        .set_node_routing(
            &bob,
            SetNodeRoutingInput {
                node_id: "root_1".into(),
                difficulty: Some("hard".into()),
                min_tier: Some(Some("A".into())),
                preferred_tier: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(r1.difficulty, "hard");
    assert_eq!(r1.min_tier.as_deref(), Some("A"));
    assert_eq!(r1.preferred_tier, None);

    let r2 = svc
        .set_node_routing(
            &bob,
            SetNodeRoutingInput {
                node_id: "root_1".into(),
                difficulty: None,
                min_tier: None,
                preferred_tier: Some(Some("S".into())),
            },
        )
        .await
        .unwrap();
    assert_eq!(r2.difficulty, "hard");
    assert_eq!(r2.min_tier.as_deref(), Some("A"));
    assert_eq!(r2.preferred_tier.as_deref(), Some("S"));

    // Prover reject_replan_proposal is Forbidden, while any planner can adjudicate proposals
    sqlx::query(
        "INSERT INTO replan_proposals \
         (proposal_id, task_id, target_node_id, proposer_member, status, \
          child_specs, glue_proof, rationale, target_version, created_at) \
         VALUES ('prop_1', 'L-goldbach-1', 'root_1', 'Ada', 'PENDING', \
                 '[]', 'trivial', 'split', 1, 100.0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert!(matches!(
        svc.reject_replan_proposal(
            &prover_actor,
            RejectReplanProposalInput {
                proposal_id: "prop_1".into(),
                review_note: "unauthorized".into(),
                small_case: String::new(),
                counterexample: String::new(),
            },
            109.0,
        )
        .await
        .unwrap_err(),
        DomainError::Forbidden(_)
    ));

    // Authorized planner (including cross-task planner Eve) can reject proposals
    let rej = svc
        .reject_replan_proposal(
            &outsider,
            RejectReplanProposalInput {
                proposal_id: "prop_1".into(),
                review_note: "lemma 2 is false".into(),
                small_case: String::new(),
                counterexample: "n = 0".into(),
            },
            110.0,
        )
        .await
        .unwrap();
    assert_eq!(rej.status, "REJECTED");
    assert!(rej.review_note.contains("Counterexample: n = 0"));

    // Non-pending proposal returns Conflict (distinct from NotFound)
    assert!(matches!(
        svc.reject_replan_proposal(
            &alice,
            RejectReplanProposalInput {
                proposal_id: "prop_1".into(),
                review_note: "again".into(),
                small_case: String::new(),
                counterexample: String::new(),
            },
            111.0,
        )
        .await
        .unwrap_err(),
        DomainError::Conflict(_)
    ));
    assert!(matches!(
        svc.reject_replan_proposal(
            &alice,
            RejectReplanProposalInput {
                proposal_id: "prop_missing".into(),
                review_note: "missing".into(),
                small_case: String::new(),
                counterexample: String::new(),
            },
            112.0,
        )
        .await
        .unwrap_err(),
        DomainError::NotFound(_)
    ));
    cleanup.finish().await;
}
