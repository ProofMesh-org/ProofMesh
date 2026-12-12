//! Synthetic selection checks and an isolated PostgreSQL transaction fixture.
use pm_data::{
    goldbach_sync::{
        import::{LeaseMetadata, Plan},
        Checkpoint,
    },
    DataError, PgPoolConfig, PgPoolHandle,
};
use pm_domain::{
    goldbach_gap::{public_gap, PublicGap},
    goldbach_sync::{Source, Update},
};
use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};

fn entry(id: &str) -> (PublicGap, LeaseMetadata<'_>) {
    let gap = public_gap(&json!({
        "id": id, "module": format!("Conjectures.Fixture.Gap{}", id.replace('-', "")),
        "statement": " ∀ n : Nat, n%2 = n%2\r\n",
        "imports": ["Mathlib", "Demo.X", "Mathlib"],
    }))
    .unwrap();
    let lease = LeaseMetadata {
        authenticated: true,
        gap: id,
        problem: "goldbach",
        kind: "prove",
        state: "working",
    };
    (gap, lease)
}

fn plan(ids: &[&str]) -> Plan {
    let selected: Vec<_> = ids.iter().map(|id| id.to_string()).collect();
    Plan::new(&selected, ids.iter().map(|id| entry(id)).collect()).unwrap()
}

#[test]
fn selection_requires_exactly_one_authenticated_working_lease_per_gap() {
    let ids = ["L-a".to_owned(), "L-b".to_owned()];
    assert_eq!(
        plan(&["L-b", "L-a"]).ids().collect::<Vec<_>>(),
        ["L-a", "L-b"]
    );
    assert!(Plan::new(&[], vec![]).is_err());
    assert!(Plan::new(&ids, vec![entry("L-a")]).is_err());
    assert!(Plan::new(&ids[..1], vec![entry("L-b")]).is_err());
    assert!(Plan::new(&ids, vec![entry("L-a"), entry("L-a")]).is_err());
    assert!(Plan::new(
        &["L-a".into(), "L-a".into()],
        vec![entry("L-a"), entry("L-a")]
    )
    .is_err());
    let (gap, lease) = entry("L-a");
    for bad in [
        LeaseMetadata {
            authenticated: false,
            ..lease
        },
        LeaseMetadata {
            gap: "L-b",
            ..lease
        },
        LeaseMetadata {
            problem: "other",
            ..lease
        },
        LeaseMetadata {
            kind: "review",
            ..lease
        },
        LeaseMetadata {
            state: "expired",
            ..lease
        },
    ] {
        assert!(Plan::new(&ids[..1], vec![(gap.clone(), bad)]).is_err());
    }
}

#[test]
fn selection_rechecks_public_contracts_and_official_ids() {
    for id in ["LocalNode", &format!("L-{}", "x".repeat(199))] {
        assert!(Plan::new(&[id.into()], vec![entry(id)]).is_err());
    }
    let (gap, lease) = entry("L-a");
    for bad in [
        PublicGap {
            frozen_statement: "True -- edited".into(),
            ..gap.clone()
        },
        PublicGap {
            module_name: "Demo.Bad".into(),
            ..gap.clone()
        },
        PublicGap {
            imports: vec!["Mathlib".into(), "Mathlib".into()],
            ..gap.clone()
        },
        PublicGap {
            imports: vec![gap.module_name.clone()],
            ..gap.clone()
        },
    ] {
        assert!(Plan::new(&["L-a".into()], vec![(bad, lease)]).is_err());
    }
}

#[tokio::test]
async fn import_is_atomic_standby_and_idempotent() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = format!(
        "pm_import_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    let config = PgPoolConfig::new(&dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let task = local.spawn_local(exercise(config));
    let result = local.run_until(task).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    result.unwrap();
}

async fn checkpoint(pool: &PgPoolHandle, source: Source) -> Checkpoint {
    let mut tx = pool.begin_read_only().await.unwrap();
    let saved = Checkpoint::load(&mut tx, source).await.unwrap();
    tx.commit().await.unwrap();
    saved
}

// Compare the business rows and scheduler documents, including generated IDs.
async fn snapshot(pool: &PgPoolHandle) -> String {
    sqlx::query_scalar(
        "SELECT jsonb_build_array(
          (SELECT jsonb_agg(t ORDER BY task_id) FROM tasks t),
          (SELECT jsonb_agg(n ORDER BY node_id) FROM nodes n),
          (SELECT jsonb_agg(a ORDER BY note_id) FROM task_notes a),
          (SELECT jsonb_agg(r ORDER BY name) FROM runtime_settings r)
        )::text",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap()
}

async fn exercise(config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    pm_data::apply_schema_migrations(&pool, &pm_data::load_schema_bundle().unwrap(), 1.)
        .await
        .unwrap();
    let db = pool.pool();
    sqlx::query(
        "INSERT INTO runtime_settings(name,value,version) VALUES
        ('goldbach_gateway_sync_state','{}',3),('goldbach_sync_state','{}',4)",
    )
    .execute(db)
    .await
    .unwrap();
    let gateway = checkpoint(&pool, Source::Gateway).await;
    assert!(plan(&["L-a"]).apply(&pool, gateway, 10.).await.is_err());
    let host = checkpoint(&pool, Source::Host).await;
    assert_eq!(host.version(), 0);
    let stale = checkpoint(&pool, Source::Host).await;
    let next = plan(&["L-z", "L-b"]).apply(&pool, host, 10.).await.unwrap();
    assert_eq!(next.version(), 1);
    assert_eq!(next.progress().last_full_sync_at, 0.);
    assert_eq!(next.progress().full_sync_runs, 0);
    assert_eq!(next.progress().priority_sync_runs, 0);
    assert_eq!(checkpoint(&pool, Source::Gateway).await.version(), 3);

    let staged: Vec<String> = sqlx::query_scalar(
        r#"SELECT t.task_id FROM tasks t JOIN nodes n USING(task_id) JOIN task_notes a USING(task_id)
           WHERE t.status='GOLDBACH_STANDBY' AND t.dispatch_enabled=0 AND t.backend='lean'
             AND t.frozen_statement='∀ n : Nat, n % 2 = n % 2'
             AND t.imports::jsonb='["Demo.X","Mathlib"]'::jsonb AND t.allowed_imports=t.imports
             AND n.parent_node_id IS NULL AND n.statement=t.frozen_statement AND n.imports=t.imports
             AND n.status='OPEN' AND n.claimed_by IS NULL AND n.lease_expires_at IS NULL
             AND a.kind='goldbach_created' AND a.author_role='host' AND a.created_at=10
           ORDER BY t.task_id"#,
    ).fetch_all(db).await.unwrap();
    assert_eq!(staged, ["L-b", "L-z"]);
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT (SELECT count(*) FROM tasks)=2 AND (SELECT count(*) FROM nodes)=2
            AND (SELECT count(*) FROM task_notes)=2 AND (SELECT count(*) FROM runtime_settings)=3
            AND NOT EXISTS(SELECT FROM exploration_settings) AND NOT EXISTS(SELECT FROM explorations)
            AND NOT EXISTS(SELECT FROM verification_jobs) AND NOT EXISTS(SELECT FROM certificate_jobs)",
    ).fetch_one(db).await.unwrap());

    // The first-writer CAS must roll back a different, newly inserted gap.
    let after = snapshot(&pool).await;
    assert!(matches!(
        plan(&["L-a"]).apply(&pool, stale, 11.).await,
        Err(DataError::Conflict(_))
    ));
    assert_eq!(snapshot(&pool).await, after);
    let replay = plan(&["L-b", "L-z"]).apply(&pool, next, 12.).await.unwrap();
    assert_eq!(replay.version(), 1);
    assert_eq!(snapshot(&pool).await, after);

    // Mixed imports must respect subsequent local policy and progress.
    sqlx::raw_sql(
        "UPDATE tasks SET status='GOLDBACH_PROVED',priority=71 WHERE task_id='L-b';
        UPDATE nodes SET status='NEEDS_REPLAN' WHERE task_id='L-b';",
    )
    .execute(db)
    .await
    .unwrap();
    let stale = checkpoint(&pool, Source::Host).await;
    let stale_replay = checkpoint(&pool, Source::Host).await;
    let mixed = plan(&["L-b", "L-c"])
        .apply(&pool, replay, 13.)
        .await
        .unwrap();
    assert_eq!(mixed.version(), 2);
    assert_eq!(mixed.progress().full_sync_runs, 0);
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT t.status='GOLDBACH_PROVED' AND t.priority=71 AND n.status='NEEDS_REPLAN'
         FROM tasks t JOIN nodes n USING(task_id) WHERE task_id='L-b'",
    )
    .fetch_one(db)
    .await
    .unwrap());
    let after = snapshot(&pool).await;
    for (id, old) in [("L-a", stale), ("L-b", stale_replay)] {
        assert!(matches!(
            plan(&[id]).apply(&pool, old, 14.).await,
            Err(DataError::Conflict(_))
        ));
        assert_eq!(snapshot(&pool).await, after);
    }

    let staged = check_gateway_cache(&pool, mixed).await;
    check_drift(&pool, staged).await;
    let stale = checkpoint(&pool, Source::Host).await;
    let pending = plan(&["L-a", "L-z", "L-zz"]);
    let mut tx = pool.begin_read_write().await.unwrap();
    let host = Checkpoint::load(&mut tx, Source::Host).await.unwrap();
    let deferred = host
        .commit(tx, Update::RateLimited { until: 20. })
        .await
        .unwrap();
    let before = snapshot(&pool).await;
    assert!(plan(&["L-a"]).apply(&pool, deferred, 19.).await.is_err());
    assert_eq!(snapshot(&pool).await, before);

    // Expiry does not revive the old selection. Both inserts around the
    // matching L-z must roll back with the stale Host checkpoint.
    assert!(matches!(
        pending.apply(&pool, stale, 20.).await,
        Err(DataError::Conflict(_))
    ));
    assert_eq!(snapshot(&pool).await, before);
    check_duplicate_selection(&pool).await;
}

async fn check_gateway_cache(pool: &PgPoolHandle, host: Checkpoint) -> Checkpoint {
    use pm_data::{
        goldbach_sync::catalogue_cache::{Resolution, Snapshot},
        GoldbachReadRepository, PgRepositories, PlannerWriteRepository,
    };
    use pm_domain::gateway_catalogue::DeskSnapshot;
    const ID: &str = "L-cache";
    let repo = PgRepositories::new(pool.clone());
    let desks = [DeskSnapshot {
        problem: "goldbach",
        manifest: &json!({"catalogue_revision": "a".repeat(40), "gaps": []}),
        registry: &json!({"gaps": []}),
        active: &[
            json!({"id": ID, "proved":false,"file": "lean/Conjectures/Fixture/Cache.lean",
                   "statement": "∀ n : Nat, n%2 = n%2", "imports": ["Mathlib"]}),
            json!({"id": "L-unselected", "file": "lean/Conjectures/Fixture/Spare.lean",
                   "statement": "True", "imports": []}),
        ],
        available: Some(2),
    }];
    let prior = repo.goldbach_catalogue().await.unwrap();
    let found = Snapshot::load(pool, 14.)
        .await
        .unwrap()
        .plan(&desks, &prior)
        .unwrap();
    let gap = found.items()[ID].registered.clone().unwrap();
    let public = public_gap(&gap).unwrap();
    let before = checkpoint(pool, Source::Gateway).await;
    let selected = Plan::new(&[ID.into()], vec![(public, entry(ID).1)]).unwrap();
    let staged = selected.apply(pool, host, 14.5).await.unwrap();
    let current = repo.goldbach_catalogue().await.unwrap();
    assert_eq!(current.len(), prior.len() + 1);
    assert!(!current.contains_key("L-unselected"));
    assert!(!current[ID].dispatch_enabled);
    let task = repo.goldbach_task_snapshot(ID).await.unwrap().unwrap();
    assert_eq!(task.root, current[ID].root);
    assert_eq!(task.status, "GOLDBACH_STANDBY");
    assert_eq!(task.module_name, "Conjectures.Fixture.Cache");
    assert_eq!(task.frozen_statement, "∀ n : Nat, n % 2 = n % 2");

    assert_eq!(
        checkpoint(pool, Source::Gateway).await.version(),
        before.version()
    );
    let gateway = found
        .apply(vec![
            (
                ID.into(),
                Resolution::Confirmed {
                    root: task.root,
                    gap,
                    inactive: false,
                    claims_only_pause: false,
                },
            ),
            ("L-unselected".into(), Resolution::Excluded),
        ])
        .await
        .unwrap();
    assert_eq!(gateway.version(), before.version() + 1);
    assert_eq!(
        checkpoint(pool, Source::Host).await.version(),
        staged.version()
    );
    let cached = Snapshot::load(pool, 15.).await.unwrap();
    let catalogue = &cached.document()["catalogue"];
    assert_eq!(catalogue.as_object().unwrap().len(), 1);
    assert_eq!(catalogue[ID]["root"], current[ID].root);
    let replay = cached.plan(&desks, &current).unwrap();
    assert_eq!(replay.items()[ID].first_seen_at, Some(14.));
    assert_eq!(replay.items()["L-unselected"].first_seen_at, Some(14.));
    staged
}

async fn check_duplicate_selection(pool: &PgPoolHandle) {
    let first = checkpoint(pool, Source::Host).await;
    let second = checkpoint(pool, Source::Host).await;
    let version = first.version();
    let progress = first.progress().clone();
    let (a, b) = tokio::join!(
        plan(&["L-d", "L-e"]).apply(pool, first, 20.),
        plan(&["L-e", "L-d"]).apply(pool, second, 20.),
    );
    let winner = match (a, b) {
        (Ok(host), Err(DataError::Conflict(_))) | (Err(DataError::Conflict(_)), Ok(host)) => host,
        other => panic!("expected one commit and one stale selection, got {other:?}"),
    };
    assert_eq!(winner.version(), version + 1);
    assert_eq!(winner.progress(), &progress);
    let staged: Vec<String> = sqlx::query_scalar(
        "SELECT t.task_id FROM tasks t JOIN nodes n USING(task_id) JOIN task_notes a USING(task_id)
         WHERE t.task_id IN ('L-d','L-e') AND t.status='GOLDBACH_STANDBY' AND t.dispatch_enabled=0
           AND n.parent_node_id IS NULL AND a.kind='goldbach_created' ORDER BY t.task_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(staged, ["L-d", "L-e"]);

    let before = snapshot(pool).await;
    let replay = plan(&["L-e", "L-d"])
        .apply(pool, winner, 21.)
        .await
        .unwrap();
    assert_eq!(replay.version(), version + 1);
    assert_eq!(snapshot(pool).await, before);
}

async fn check_drift(pool: &PgPoolHandle, host: Checkpoint) {
    // L-a sorts first, so a later conflict must also roll back its root and note.
    let cases = [
        (
            "L-x0",
            "UPDATE tasks SET module_name='Conjectures.Fixture.Other' WHERE task_id=$1",
        ),
        (
            "L-x1",
            "UPDATE tasks SET frozen_statement='False' WHERE task_id=$1",
        ),
        ("L-x2", "UPDATE tasks SET imports='[]' WHERE task_id=$1"),
        (
            "L-x3",
            "UPDATE tasks SET allowed_imports='[]' WHERE task_id=$1",
        ),
        ("L-x4", "UPDATE tasks SET backend='mock' WHERE task_id=$1"),
        (
            "L-x5",
            "UPDATE tasks SET shared_prelude='changed' WHERE task_id=$1",
        ),
        (
            "L-x6",
            "UPDATE nodes SET statement='False' WHERE task_id=$1",
        ),
        ("L-x7", "UPDATE nodes SET imports='[]' WHERE task_id=$1"),
        ("L-x8", "DELETE FROM nodes WHERE task_id=$1"),
        (
            "L-x9",
            "INSERT INTO nodes(node_id, task_id, statement, imports)
                  SELECT 'extra_root',task_id,statement,imports FROM nodes WHERE task_id=$1",
        ),
    ];
    let ids = cases.map(|(id, _)| id);
    plan(&ids).apply(pool, host, 15.).await.unwrap();
    for (id, update) in cases {
        sqlx::query(update)
            .bind(id)
            .execute(pool.pool())
            .await
            .unwrap();
        let before = snapshot(pool).await;
        let host = checkpoint(pool, Source::Host).await;
        assert!(
            matches!(
                plan(&[id, "L-a"]).apply(pool, host, 16.).await,
                Err(DataError::Conflict(_))
            ),
            "{update}"
        );
        assert_eq!(snapshot(pool).await, before);
    }
}
