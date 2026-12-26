//! Run against PostgreSQL 16. Each test owns a private v3 -> v4 upgrade.
use pm_data::{
    apply_schema_migrations, load_schema_bundle, ExternalVerifierRepository, LeaseReclaimer,
    PgPoolConfig, PgPoolHandle, PgRepositories, ProjectRepository,
};
use pm_domain::{
    projects::{
        Binding, Claim, Decision, DispatchGuard, NewWork, ProjectAction as Action, ProjectPage,
        ProjectVisibility, Review, Source, Submission,
    },
    DomainError,
};
use serde_json::{json, Value};
use std::{env, time::Duration};

#[path = "common/test_schema.rs"]
mod test_schema;

struct Fixture {
    admin: PgPoolHandle,
    pool: PgPoolHandle,
    schema: String,
    repo: PgRepositories,
}

impl Fixture {
    async fn setup(label: &str) -> Option<Self> {
        let Ok(url) = env::var("PROOFMESH_DATABASE_URL") else {
            assert_ne!(
                env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
                Ok("1"),
                "set PROOFMESH_DATABASE_URL"
            );
            eprintln!("skipping PG project contract (no test database configured)");
            return None;
        };
        let admin = PgPoolHandle::connect(&PgPoolConfig::new(&url))
            .await
            .unwrap();
        let prefix = format!("projects_{label}");
        let schema = test_schema::create(&admin, &prefix).await;
        let pool = PgPoolHandle::connect(&PgPoolConfig::new(&url).with_schema(&schema))
            .await
            .unwrap();
        let mut previous = load_schema_bundle().unwrap();
        previous.migrations.retain(|m| m.version <= 12);
        apply_schema_migrations(&pool, &previous, 1.).await.unwrap();
        sqlx::query(
            "INSERT INTO runtime_settings(name,value,version) VALUES ('upgrade_fixture','true',1)",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        let current = load_schema_bundle().unwrap();
        let report = apply_schema_migrations(&pool, &current, 2.).await.unwrap();
        assert!(report.applied_versions.contains(&16));
        assert!(report.applied_versions.contains(&18));
        assert!(apply_schema_migrations(&pool, &current, 3.)
            .await
            .unwrap()
            .applied_versions
            .is_empty());
        let repo = PgRepositories::new(pool.clone());
        Some(Self {
            admin,
            pool,
            schema,
            repo,
        })
    }

    async fn finish(self) {
        // The prior migration ledger and the operator's data remain usable.
        let mut previous = load_schema_bundle().unwrap();
        previous.migrations.retain(|m| m.version <= 12);
        assert!(apply_schema_migrations(&self.pool, &previous, 4.)
            .await
            .unwrap()
            .applied_versions
            .is_empty());
        let value: String =
            sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name='upgrade_fixture'")
                .fetch_one(self.pool.pool())
                .await
                .unwrap();
        assert_eq!(value, "true");
        self.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }

    async fn run(&self, actor: &str, op: Action) -> Result<Value, DomainError> {
        self.run_as("demo", Some(actor), op).await
    }

    async fn run_as(
        &self,
        project: &str,
        actor: Option<&str>,
        op: Action,
    ) -> Result<Value, DomainError> {
        self.run_as_with_guard_ttl(project, actor, op, Some(Duration::from_secs(1800)))
            .await
    }

    async fn run_as_with_guard_ttl(
        &self,
        project: &str,
        actor: Option<&str>,
        op: Action,
        guard_ttl: Option<Duration>,
    ) -> Result<Value, DomainError> {
        op.validate(project)?;
        self.repo
            .project_action(project, actor, &op, Duration::from_secs(600), guard_ttl)
            .await
    }

    async fn init(&self) {
        self.run(
            "owner",
            Action::Create {
                title: "Demo".into(),
                members: vec!["a".into(), "b".into()],
                visibility: ProjectVisibility::Private,
            },
        )
        .await
        .unwrap();
        for name in ["input", "output"] {
            self.run("owner", binding(name, 0, "v1", true))
                .await
                .unwrap();
        }
        self.run("owner", new_work("experiment", None))
            .await
            .unwrap();
    }

    async fn count(&self, kind: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM pm_work_events WHERE event_kind=$1")
            .bind(kind)
            .fetch_one(self.pool.pool())
            .await
            .unwrap()
    }
}

fn binding(name: &str, revision: i64, version: &str, enabled: bool) -> Action {
    let input = json!({
        "expected_revision": revision, "enabled": enabled,
        "manifest": {
            "schema_version": 1, "bench_id": name, "version": version, "display_name": "Fixture",
            "work_kinds": {"test": {}}, "delivery_kinds": {"report": {}}
        }
    });
    Action::Bind(name.into(), serde_json::from_value(input).unwrap())
}

fn new_work(id: &str, source: Option<&str>) -> Action {
    Action::CreateWork(NewWork {
        work_id: id.into(),
        bench_id: if source.is_some() { "output" } else { "input" }.into(),
        manifest_version: "v1".into(),
        kind: "test".into(),
        title: "Synthetic".into(),
        spec: json!({"task_id": id}),
        source: source.map(|s| Source {
            delivery_id: s.into(),
            version: 1,
        }),
        sources: Vec::new(),
    })
}

fn claim(version: i64, epoch: i64) -> Action {
    Action::Claim(
        "experiment".into(),
        Claim {
            work_version: version,
            expected_epoch: epoch,
        },
    )
}

fn submit(version: i64, epoch: i64, key: &str, content: &str) -> Action {
    Action::Submit(
        "experiment".into(),
        Submission {
            work_version: version,
            lease_epoch: epoch,
            request_id: key.into(),
            kind: "report".into(),
            input_fingerprint: "fixture".into(),
            config_sha256: "a".repeat(64),
            evidence_level: "observation".into(),
            content: content.into(),
        },
    )
}

fn review(id: &str, version: i64, decision: Decision) -> Action {
    Action::Review(
        id.into(),
        Review {
            version,
            decision,
            note: "manual review".into(),
        },
    )
}

fn one_winner(a: Result<Value, DomainError>, b: Result<Value, DomainError>) -> Value {
    match (a, b) {
        (Ok(result), Err(DomainError::Conflict(_)))
        | (Err(DomainError::Conflict(_)), Ok(result)) => result,
        pair => panic!("expected one winner and one conflict, got {pair:?}"),
    }
}

fn available() -> Action {
    Action::ListWork {
        page: ProjectPage::new(20, None).unwrap(),
        claimable_only: true,
    }
}

fn submissions(after: Option<String>, pending_only: bool) -> Action {
    Action::ListDeliveries {
        page: ProjectPage::new(1, after).unwrap(),
        pending_only,
    }
}

#[tokio::test]
async fn discovery_pages_filter_members_before_the_limit_and_do_not_write() {
    let Some(f) = Fixture::setup("discovery").await else {
        return;
    };
    f.init().await;
    for (key, owner) in [("a-hidden", "other"), ("next", "a"), ("z-hidden", "other")] {
        let create = Action::Create {
            title: key.into(),
            members: vec![],
            visibility: ProjectVisibility::Private,
        };
        f.repo
            .project_action(
                key,
                Some(owner),
                &create,
                Duration::from_secs(600),
                Some(Duration::from_secs(1800)),
            )
            .await
            .unwrap();
    }
    let first = f
        .repo
        .list_projects(Some("a"), &ProjectPage::new(1, None).unwrap())
        .await
        .unwrap();
    assert_eq!(
        first,
        json!({"items":[{"project_id":"demo","owner_id":"owner","title":"Demo","visibility":"private"}],"next_after":"demo"})
    );
    let after = first["next_after"].as_str().unwrap().to_string();
    let next = f
        .repo
        .list_projects(Some("a"), &ProjectPage::new(1, Some(after)).unwrap())
        .await
        .unwrap();
    assert_eq!(next["items"][0]["project_id"], "next");
    assert_eq!(next["next_after"], Value::Null);
    for op in [available(), submissions(None, false)] {
        assert!(matches!(
            f.run("other", op).await,
            Err(DomainError::NotFound(_))
        ));
    }
    let visible = f.run("a", available()).await.unwrap();
    assert_eq!(visible["items"][0]["work_id"], "experiment");
    assert_eq!(visible["items"][0]["lease_epoch"], 0);
    assert_eq!(f.count("work.claimed").await, 0);
    f.finish().await;
}

#[tokio::test]
async fn dispatch_guard_pins_accepted_work_until_owner_releases_and_tombstones_ids() {
    let Some(f) = Fixture::setup("dispatch_guard").await else {
        return;
    };
    f.init().await;
    f.run("a", claim(1, 0)).await.unwrap();
    f.run(
        "a",
        Action::Submit(
            "experiment".into(),
            Submission {
                work_version: 1,
                lease_epoch: 1,
                request_id: "guard-submit".into(),
                kind: "report".into(),
                input_fingerprint: "fixture".into(),
                config_sha256: "a".repeat(64),
                evidence_level: "l2_merged".into(),
                content: "verified source".into(),
            },
        ),
    )
    .await
    .unwrap();
    let delivery: String = sqlx::query_scalar(
        "SELECT delivery_id FROM pm_deliveries WHERE project_id='demo' AND work_id='experiment'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    f.run("owner", review(&delivery, 1, Decision::Accepted))
        .await
        .unwrap();
    // The manifest has no auto-verify capability. Review alone remains sufficient.
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pm_delivery_verifications")
            .fetch_one(f.pool.pool())
            .await
            .unwrap(),
        0
    );
    let sha: String = sqlx::query_scalar(
        "SELECT content_sha256 FROM pm_deliveries WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&delivery)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    let guard_id = "00112233-4455-4677-8899-aabbccddeeff";
    let guard = || {
        Action::DispatchGuard(
            "experiment".into(),
            DispatchGuard {
                guard_id: guard_id.into(),
                delivery_id: delivery.clone(),
                work_version: 1,
                lease_epoch: 1,
                manifest_version: "v1".into(),
                bench_id: "input".into(),
                kind: "test".into(),
                content_sha256: sha.clone(),
                evidence_level: None,
                ttl_secs: None,
            },
        )
    };
    let early_id = "10112233-4455-4677-8899-aabbccddeeff";
    assert_eq!(
        f.run(
            "owner",
            Action::ReleaseDispatchGuard("experiment".into(), early_id.into())
        )
        .await
        .unwrap(),
        json!({"guard_id":early_id,"active":false})
    );
    let delayed = Action::DispatchGuard(
        "experiment".into(),
        DispatchGuard {
            guard_id: early_id.into(),
            delivery_id: delivery.clone(),
            work_version: 1,
            lease_epoch: 1,
            manifest_version: "v1".into(),
            bench_id: "input".into(),
            kind: "test".into(),
            content_sha256: sha.clone(),
            evidence_level: None,
            ttl_secs: None,
        },
    );
    assert!(matches!(
        f.run("owner", delayed).await,
        Err(DomainError::Conflict(ref code)) if code == "dispatch_guard_id_released"
    ));
    sqlx::query("UPDATE pm_work_items SET spec='{}'::jsonb WHERE project_id='demo' AND work_id='experiment'")
        .execute(f.pool.pool()).await.unwrap();
    let null_spec_guard = Action::DispatchGuard(
        "experiment".into(),
        DispatchGuard {
            guard_id: "30112233-4455-4677-8899-aabbccddeeff".into(),
            delivery_id: delivery.clone(),
            work_version: 1,
            lease_epoch: 1,
            manifest_version: "v1".into(),
            bench_id: "input".into(),
            kind: "test".into(),
            content_sha256: sha.clone(),
            evidence_level: None,
            ttl_secs: None,
        },
    );
    assert!(matches!(f.run("owner", null_spec_guard).await,
        Err(DomainError::Conflict(ref code)) if code == "dispatch_target_not_current"));
    sqlx::query("UPDATE pm_work_items SET spec=jsonb_build_object('task_id','experiment') WHERE project_id='demo' AND work_id='experiment'")
        .execute(f.pool.pool()).await.unwrap();
    let acquired = f.run("owner", guard()).await.unwrap();
    assert_eq!(acquired["guard_id"], guard_id);
    assert_eq!(acquired["active"], true);
    assert!(acquired["expires_at"].is_string());
    let work_view = f
        .run("owner", Action::Work("experiment".into()))
        .await
        .unwrap();
    assert_eq!(work_view["active_dispatch_guard"]["guard_id"], guard_id);
    assert_eq!(work_view["active_dispatch_guard"]["delivery_id"], delivery);
    assert!(work_view["active_dispatch_guard"]["expires_at"].is_string());
    assert!(matches!(
        f.run("a", guard()).await,
        Err(DomainError::Forbidden(_))
    ));
    f.run("owner", new_work("other", None)).await.unwrap();
    assert!(matches!(
        f.run(
            "owner",
            Action::ReleaseDispatchGuard("other".into(), guard_id.into())
        )
        .await,
        Err(DomainError::Conflict(_))
    ));
    assert!(matches!(
        f.run("owner", claim(1, 1)).await,
        Err(DomainError::Conflict(ref code)) if code == "work_not_claimable"
    ));
    let release = || Action::ReleaseDispatchGuard("experiment".into(), guard_id.into());
    let (release_result, bind_result) = tokio::join!(
        f.run("owner", release()),
        f.run("owner", binding("input", 1, "v2", true))
    );
    assert_eq!(
        release_result.unwrap(),
        json!({"guard_id":guard_id,"active":false})
    );
    if bind_result.is_err() {
        assert!(
            matches!(bind_result, Err(DomainError::Conflict(ref code)) if code == "dispatch_guard_active")
        );
        f.run("owner", binding("input", 1, "v2", true))
            .await
            .unwrap();
    }
    assert_eq!(
        f.run("owner", release()).await.unwrap(),
        json!({"guard_id":guard_id,"active":false})
    );
    assert!(matches!(
        f.run("owner", guard()).await,
        Err(DomainError::Conflict(ref code)) if code == "dispatch_target_not_current"
    ));
    let stale_manifest = Action::DispatchGuard(
        "experiment".into(),
        DispatchGuard {
            guard_id: "20112233-4455-4677-8899-aabbccddeeff".into(),
            delivery_id: delivery.clone(),
            work_version: 1,
            lease_epoch: 1,
            manifest_version: "v1".into(),
            bench_id: "input".into(),
            kind: "test".into(),
            content_sha256: sha.clone(),
            evidence_level: None,
            ttl_secs: None,
        },
    );
    assert!(matches!(
        f.run("owner", stale_manifest).await,
        Err(DomainError::Conflict(ref code)) if code == "dispatch_target_not_current"
    ));
    f.run("owner", binding("input", 2, "v2", false))
        .await
        .unwrap();
    f.finish().await;
}

#[tokio::test]
async fn dispatch_guard_allows_skipping_superseded_verification_and_returns_conflict_without_delivery(
) {
    let Some(f) = Fixture::setup("guard_verif").await else {
        return;
    };
    f.init().await;

    // 1. Work with no delivery yet MUST return Conflict("dispatch_target_not_current"), NOT NotFound.
    assert!(matches!(
        f.run(
            "owner",
            Action::DispatchGuard(
                "experiment".into(),
                DispatchGuard {
                    guard_id: "40112233-4455-4677-8899-aabbccddeeff".into(),
                    delivery_id: "del-nonexistent".into(),
                    work_version: 1,
                    lease_epoch: 1,
                    manifest_version: "v1".into(),
                    bench_id: "input".into(),
                    kind: "test".into(),
                    content_sha256: "b".repeat(64),
                    evidence_level: None,
                    ttl_secs: None,
                },
            ),
        )
        .await,
        Err(DomainError::Conflict(ref code)) if code == "dispatch_target_not_current"
    ));

    // 2. Submit v1 -> needs_revision (bumps work to v2), then submit v2 -> accepted.
    f.run("a", claim(1, 0)).await.unwrap();
    f.run(
        "a",
        Action::Submit(
            "experiment".into(),
            Submission {
                work_version: 1,
                lease_epoch: 1,
                request_id: "req-v1".into(),
                kind: "report".into(),
                input_fingerprint: "fixture".into(),
                config_sha256: "a".repeat(64),
                evidence_level: "l2_merged".into(),
                content: "draft v1".into(),
            },
        ),
    )
    .await
    .unwrap();
    let d1: String = sqlx::query_scalar(
        "SELECT delivery_id FROM pm_deliveries WHERE project_id='demo' AND work_id='experiment' AND version=1",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    let sha1: String = sqlx::query_scalar(
        "SELECT content_sha256 FROM pm_deliveries WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&d1)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    f.run("owner", review(&d1, 1, Decision::NeedsRevision))
        .await
        .unwrap();

    // Re-claim at v2 (epoch 1 -> 2), submit v2, accept v2.
    f.run("a", claim(2, 1)).await.unwrap();
    f.run(
        "a",
        Action::Submit(
            "experiment".into(),
            Submission {
                work_version: 2,
                lease_epoch: 2,
                request_id: "req-v2".into(),
                kind: "report".into(),
                input_fingerprint: "fixture".into(),
                config_sha256: "b".repeat(64),
                evidence_level: "l2_merged".into(),
                content: "verified v2".into(),
            },
        ),
    )
    .await
    .unwrap();
    let d2: String = sqlx::query_scalar(
        "SELECT delivery_id FROM pm_deliveries WHERE project_id='demo' AND work_id='experiment' AND version=2",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    let sha2: String = sqlx::query_scalar(
        "SELECT content_sha256 FROM pm_deliveries WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&d2)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    f.run("owner", review(&d2, 2, Decision::Accepted))
        .await
        .unwrap();

    // Seed pm_delivery_verifications rows for both old superseded d1 and current accepted d2.
    sqlx::query(
        "INSERT INTO pm_delivery_verifications
         (project_id, delivery_id, work_id, work_version, bench_id, manifest_version,
          delivery_kind, capability, delivery_content_sha256, dispatch_state, verification_status)
         VALUES
         ('demo', $1, 'experiment', 1, 'input', 'v1', 'report', 'lean_verify', $2, 'pending_dispatch', 'unverified'),
         ('demo', $3, 'experiment', 2, 'input', 'v1', 'report', 'lean_verify', $4, 'completed', 'verified')",
    )
    .bind(&d1)
    .bind(&sha1)
    .bind(&d2)
    .bind(&sha2)
    .execute(f.pool.pool())
    .await
    .unwrap();

    // Acquire guard on current delivery d2.
    let g2 = "50112233-4455-4677-8899-aabbccddeeff";
    f.run(
        "owner",
        Action::DispatchGuard(
            "experiment".into(),
            DispatchGuard {
                guard_id: g2.into(),
                delivery_id: d2.clone(),
                work_version: 2,
                lease_epoch: 2,
                manifest_version: "v1".into(),
                bench_id: "input".into(),
                kind: "test".into(),
                content_sha256: sha2.clone(),
                evidence_level: None,
                ttl_secs: None,
            },
        ),
    )
    .await
    .unwrap();

    // Mutating or deleting the GUARDED delivery d2's verification row MUST be blocked.
    assert!(sqlx::query(
        "UPDATE pm_delivery_verifications SET verification_status='failed' WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&d2)
    .execute(f.pool.pool())
    .await
    .is_err());
    assert!(sqlx::query(
        "DELETE FROM pm_delivery_verifications WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&d2)
    .execute(f.pool.pool())
    .await
    .is_err());

    // Skipping/updating the SUPERSEDED delivery d1's verification row on the SAME work MUST succeed!
    let skipped = sqlx::query(
        "UPDATE pm_delivery_verifications v
         SET dispatch_state='skipped', verification_status='unverified', updated_at=clock_timestamp()
         FROM pm_deliveries d, pm_work_items w
         WHERE (d.project_id, d.delivery_id) = (v.project_id, v.delivery_id)
           AND (w.project_id, w.work_id) = (v.project_id, v.work_id)
           AND v.dispatch_state = 'pending_dispatch'
           AND (d.review_status = 'needs_revision' OR v.work_version <> w.version)",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(skipped.rows_affected(), 1);

    f.run(
        "owner",
        Action::ReleaseDispatchGuard("experiment".into(), g2.into()),
    )
    .await
    .unwrap();
    f.finish().await;
}

#[tokio::test]
async fn concurrent_claim_expiry_and_receipt_replay() {
    let Some(f) = Fixture::setup("race").await else {
        return;
    };
    f.init().await;
    let (a, b) = tokio::join!(f.run("a", claim(1, 0)), f.run("b", claim(1, 0)));
    let winner = one_winner(a, b);
    let first = winner["holder_id"].as_str().unwrap();
    let next = if first == "a" { "b" } else { "a" };
    assert_eq!(winner["lease_epoch"], 1);
    assert_eq!(f.count("work.claimed").await, 1);
    assert_eq!(f.run(next, available()).await.unwrap()["items"], json!([]));
    // Expiry is lazy and must fence even the previous holder before reclaim.
    sqlx::query("UPDATE pm_work_items SET expires_at=clock_timestamp()-interval '1 second'")
        .execute(f.pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        f.run(first, submit(1, 1, "late", "old")).await,
        Err(DomainError::Conflict(_))
    ));
    let open = f
        .run(next, Action::Work("experiment".into()))
        .await
        .unwrap();
    assert_eq!(open["status"], "OPEN");
    assert!(open["holder_id"].is_null());
    let expired = f.run(next, available()).await.unwrap();
    assert_eq!(expired["items"][0]["status"], "OPEN");
    assert_eq!(expired["items"][0]["lease_epoch"], 1);
    assert_eq!(f.count("work.claimed").await, 1);
    assert_eq!(f.run(next, claim(1, 1)).await.unwrap()["lease_epoch"], 2);
    for (actor, version, epoch) in [(first, 1, 1), (first, 1, 2), (next, 1, 1), (next, 2, 2)] {
        assert!(matches!(
            f.run(actor, submit(version, epoch, "same", "old")).await,
            Err(DomainError::Conflict(_))
        ));
    }
    let send = || f.run(next, submit(1, 2, "same", "result"));
    let (a, b, c) = tokio::join!(send(), send(), send());
    let receipt = a.unwrap();
    assert_eq!(receipt, b.unwrap());
    assert_eq!(receipt, c.unwrap());
    assert_eq!(f.count("delivery.submitted").await, 1);
    assert!(matches!(
        f.run(next, submit(1, 2, "same", "different")).await,
        Err(DomainError::Conflict(_))
    ));
    assert!(matches!(
        f.run("outsider", Action::Work("experiment".into())).await,
        Err(DomainError::NotFound(_))
    ));
    let id = receipt["delivery_id"].as_str().unwrap();
    assert!(matches!(
        f.run(next, review(id, 1, Decision::Accepted)).await,
        Err(DomainError::Forbidden(_))
    ));
    let accepted = || f.run("owner", review(id, 1, Decision::Accepted));
    let (a, b) = tokio::join!(accepted(), accepted());
    assert_eq!(a.unwrap(), b.unwrap());
    assert_eq!(f.count("delivery.accepted").await, 1);
    assert_eq!(send().await.unwrap(), receipt);

    let link = || f.run("owner", new_work("followup", Some(id)));
    let (a, b) = tokio::join!(link(), link());
    assert_eq!(a.unwrap(), b.unwrap());
    // One accepted decomposition delivery may fan out to another child work.
    let duplicate = f
        .run("owner", new_work("duplicate", Some(id)))
        .await
        .unwrap();
    assert_eq!(duplicate["work_id"], "duplicate");
    assert_eq!(f.count("work.created").await, 3);
    f.finish().await;
}

#[tokio::test]
async fn stale_manifest_and_review_fences_survive_revisions() {
    let Some(f) = Fixture::setup("version").await else {
        return;
    };
    f.init().await;
    f.run("a", claim(1, 0)).await.unwrap();
    let (a, b) = tokio::join!(
        f.run("owner", binding("input", 1, "v2", true)),
        f.run("owner", binding("input", 1, "v3", true))
    );
    assert_eq!(one_winner(a, b)["revision"], 2);
    let old = f.run("a", submit(1, 1, "r1", "first")).await.unwrap();
    let id = old["delivery_id"].as_str().unwrap();
    assert_eq!(old["manifest_version"], "v1");
    f.run("owner", review(id, 1, Decision::NeedsRevision))
        .await
        .unwrap();
    assert!(matches!(
        f.run("owner", new_work("invalid", Some(id))).await,
        Err(DomainError::Conflict(_))
    ));
    assert!(matches!(
        f.run("a", claim(1, 1)).await,
        Err(DomainError::Conflict(_))
    ));
    f.run("a", claim(2, 1)).await.unwrap();
    assert_eq!(f.run("a", submit(1, 1, "r1", "first")).await.unwrap(), old);
    assert!(matches!(
        f.run("a", submit(2, 2, "r1", "first")).await,
        Err(DomainError::Conflict(_))
    ));
    let next = f.run("a", submit(2, 2, "r2", "second")).await.unwrap();
    assert_eq!(next["version"], 2);
    let latest = next["delivery_id"].as_str().unwrap();
    let pending = f.run("owner", submissions(None, true)).await.unwrap();
    assert_eq!(pending["items"][0]["delivery_id"], latest);
    assert_eq!(pending["items"][0]["is_current"], true);
    assert_eq!(pending["items"][0]["manifest_version"], "v1");
    assert_eq!(pending["next_after"], Value::Null);
    let first = f.run("b", submissions(None, false)).await.unwrap();
    let cursor = first["next_after"].as_str().unwrap();
    assert_eq!(first["items"][0]["delivery_id"], cursor);
    let second = f
        .run("b", submissions(Some(cursor.into()), false))
        .await
        .unwrap();
    assert_eq!(second["next_after"], Value::Null);
    let mut seen = Vec::new();
    for item in [&first["items"][0], &second["items"][0]] {
        assert_eq!(item["is_current"], item["version"] == 2);
        seen.push(item["version"].as_i64().unwrap());
    }
    seen.sort();
    assert_eq!(seen, [1, 2]);
    let (a, b) = tokio::join!(
        f.run("owner", review(latest, 2, Decision::Accepted)),
        f.run("b", review(latest, 2, Decision::NeedsRevision))
    );
    let decision = one_winner(a, b);
    let work = f
        .run("owner", Action::Work("experiment".into()))
        .await
        .unwrap();
    match decision["review_status"].as_str().unwrap() {
        "accepted" => assert_eq!(work["status"], "ACCEPTED"),
        "needs_revision" => assert_eq!(work["work_version"], 3),
        other => panic!("unknown decision {other}"),
    }
    assert_eq!(
        f.count("delivery.accepted").await + f.count("delivery.needs_revision").await,
        2
    );
    f.finish().await;
}

#[tokio::test]
async fn work_replay_waiting_for_a_new_manifest_keeps_its_original_receipt() {
    let Some(f) = Fixture::setup("rebind").await else {
        return;
    };
    f.init().await;
    let replay = || f.run("owner", new_work("experiment", None));
    let expected = replay().await.unwrap();
    let mut edit = f.pool.begin_read_write().await.unwrap();
    sqlx::query(
        "INSERT INTO pm_bench_manifests (project_id,bench_id,version,manifest)
         SELECT project_id,bench_id,'v2',manifest || jsonb_build_object('version','v2')
         FROM pm_bench_manifests WHERE project_id='demo' AND bench_id='input'",
    )
    .execute(&mut *edit)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE pm_project_benches SET revision=2,manifest_version='v2'
         WHERE project_id='demo' AND bench_id='input'",
    )
    .execute(&mut *edit)
    .await
    .unwrap();
    // A transaction-scoped pg_stat_activity snapshot can miss a replay that
    // opens a new connection after our first poll. Read live lock waiters.
    let commit = async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks
                 WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *edit)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
        edit.commit().await.unwrap();
    };
    let (result, committed) = tokio::join!(
        replay(),
        tokio::time::timeout(Duration::from_secs(5), commit)
    );
    committed.expect("the replay did not contend with the binding update");
    assert_eq!(result.unwrap(), expected);
    assert_eq!(f.count("work.created").await, 1);
    assert_eq!(
        f.run("owner", new_work("new-experiment", None)).await,
        Err(DomainError::Conflict("manifest_changed".into()))
    );
    f.finish().await;
}

#[tokio::test]
async fn production_drain_preserves_delivery_replay_and_resumes_claims() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    #[derive(Debug)]
    struct Gate(AtomicBool);
    impl pm_domain::ClaimDrain for Gate {
        fn active(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }
    let Some(mut f) = Fixture::setup("drain").await else {
        return;
    };
    let gate = Arc::new(Gate(AtomicBool::new(false)));
    f.repo = f.repo.with_claim_drain(Some(gate.clone()));
    f.init().await;
    f.run("owner", new_work("next", None)).await.unwrap();
    f.run("a", claim(1, 0)).await.unwrap();
    gate.0.store(true, Ordering::SeqCst);
    assert_eq!(f.run("a", available()).await.unwrap()["items"], json!([]));
    let next = || {
        Action::Claim(
            "next".into(),
            Claim {
                work_version: 1,
                expected_epoch: 0,
            },
        )
    };
    assert_eq!(
        f.run("b", next()).await,
        Err(DomainError::Conflict("host_draining".into()))
    );
    assert_eq!(f.count("work.claimed").await, 1);
    let submission = || submit(1, 1, "drain", "finished");
    let receipt = f.run("a", submission()).await.unwrap();
    assert_eq!(f.run("a", submission()).await.unwrap(), receipt);
    assert_eq!(f.count("delivery.submitted").await, 1);
    gate.0.store(false, Ordering::SeqCst);
    assert_eq!(f.run("b", next()).await.unwrap()["lease_epoch"], 1);
    f.finish().await;
}

#[tokio::test]
async fn maintenance_and_dispatch_controls_apply_to_project_work() {
    let Some(f) = Fixture::setup("controls").await else {
        return;
    };
    f.init().await;
    let db = f.pool.pool();
    sqlx::query(
        "INSERT INTO host_maintenance(singleton,enabled) VALUES(1,1)
         ON CONFLICT(singleton) DO UPDATE SET enabled=1",
    )
    .execute(db)
    .await
    .unwrap();
    let page = ProjectPage::new(20, None).unwrap();
    assert_eq!(
        f.repo.list_projects(Some("owner"), &page).await,
        Err(DomainError::ServiceUnavailable("host_maintenance".into()))
    );
    for op in [
        Action::Inspect,
        claim(1, 0),
        available(),
        submissions(None, true),
    ] {
        assert_eq!(
            f.run("a", op).await,
            Err(DomainError::ServiceUnavailable("host_maintenance".into()))
        );
    }
    sqlx::query("UPDATE host_maintenance SET enabled=0")
        .execute(db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES('experiment','Demo','True','[]','lean')",
    )
    .execute(db)
    .await
    .unwrap();
    for mode in ["pause", "focus", "normal"] {
        sqlx::query(
            "INSERT INTO global_notices
             (publisher,request_key,audience,body,level,public,action,task_id,created_at,starts_at)
             VALUES ('admin',$1,'agent','fixture','info',0,$1,
                 CASE WHEN $1='focus' THEN 'experiment' END,1,1)",
        )
        .bind(mode)
        .execute(db)
        .await
        .unwrap();
        let items = f.run("a", available()).await.unwrap();
        assert_eq!(
            items["items"].as_array().unwrap().len(),
            usize::from(mode == "normal")
        );
        if mode != "normal" {
            assert_eq!(
                f.run("a", claim(1, 0)).await,
                Err(DomainError::Conflict("dispatch_restricted".into()))
            );
            let work = f.run("a", Action::Work("experiment".into())).await.unwrap();
            assert_eq!(work["lease_epoch"], 0);
        }
    }
    assert_eq!(f.run("a", claim(1, 0)).await.unwrap()["lease_epoch"], 1);
    assert_eq!(f.count("work.claimed").await, 1);
    f.finish().await;
}

#[tokio::test]
async fn missing_event_rolls_back_the_delivery_and_lease_release() {
    let Some(f) = Fixture::setup("atomic").await else {
        return;
    };
    f.init().await;
    f.run("a", claim(1, 0)).await.unwrap();
    sqlx::query("ALTER TABLE pm_work_events ADD CONSTRAINT simulate_failure CHECK (event_kind <> 'delivery.submitted')")
        .execute(f.pool.pool()).await.unwrap();
    let send = || f.run("a", submit(1, 1, "request", "result"));
    assert_eq!(
        send().await,
        Err(DomainError::Internal("internal_error".into()))
    );
    let work = f.run("a", Action::Work("experiment".into())).await.unwrap();
    assert_eq!(work["status"], "LEASED");
    assert_eq!(work["holder_id"], "a");
    assert!(work["delivery_id"].is_null());
    sqlx::query("ALTER TABLE pm_work_events DROP CONSTRAINT simulate_failure")
        .execute(f.pool.pool())
        .await
        .unwrap();
    send().await.unwrap();
    assert_eq!(f.count("delivery.submitted").await, 1);
    f.finish().await;
}

#[tokio::test]
async fn migration_0018_defaults_existing_projects_to_private_and_enforces_visibility() {
    let Ok(url) = env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "set PROOFMESH_DATABASE_URL"
        );
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&url))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "projects_vis18").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&url).with_schema(&schema))
        .await
        .unwrap();
    let mut prior = load_schema_bundle().unwrap();
    prior.migrations.retain(|m| m.version <= 17);
    apply_schema_migrations(&pool, &prior, 1.).await.unwrap();
    sqlx::query(
        "INSERT INTO pm_projects(project_id,title,owner_id,members)
         VALUES('legacy','Legacy','owner',ARRAY['a'])",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let current = load_schema_bundle().unwrap();
    let report = apply_schema_migrations(&pool, &current, 2.).await.unwrap();
    let expected: Vec<i32> = current
        .migrations
        .iter()
        .map(|m| m.version)
        .filter(|&v| v > 17)
        .collect();
    assert!(expected.contains(&18));
    assert_eq!(report.applied_versions, expected);
    let vis: String =
        sqlx::query_scalar("SELECT visibility FROM pm_projects WHERE project_id='legacy'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(vis, "private");
    let invalid = sqlx::query(
        "INSERT INTO pm_projects(project_id,title,owner_id,members,visibility)
         VALUES('bad','Bad','owner',ARRAY[]::text[],'unlisted')",
    )
    .execute(pool.pool())
    .await
    .unwrap_err();
    assert_eq!(
        invalid.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    let idx: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes
         WHERE schemaname=current_schema() AND indexname='pm_projects_public_id'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(idx.contains("WHERE (visibility = 'public'::text)"), "{idx}");

    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
}

#[tokio::test]
async fn reclaimer_pages_guards_independently_of_a_locked_node_and_retries_busy_guards() {
    let Some(f) = Fixture::setup("guard_batches").await else {
        return;
    };
    f.init().await;
    sqlx::query(
        "WITH t AS (
             INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
             VALUES ('guard-test', 'Demo', 'True', '[]', 'lean') RETURNING task_id
         )
         INSERT INTO nodes(task_id, node_id, statement, imports, status, lease_expires_at)
         SELECT task_id, 'busy', 'True', '[]', 'LEASED', 999 FROM t",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "WITH items AS (
             INSERT INTO pm_work_items(
                 project_id, work_id, bench_id, manifest_version, kind, title, spec, created_by,
                 status, lease_epoch
             )
             SELECT 'demo', 'w' || i, 'input', 'v1', 'test', 'Test', '{}', 'owner', 'ACCEPTED', 1
             FROM generate_series(1, 132) i RETURNING work_id
         ), deliveries AS (
             INSERT INTO pm_deliveries(
                 project_id, work_id, version, author_id, lease_epoch, request_id, kind,
                 input_fingerprint, config_sha256, evidence_level, content, content_sha256,
                 review_status, reviewer_id, review_note
             )
             SELECT 'demo', work_id, 1, 'a', 1, work_id, 'report', 'fixture', repeat('a', 64),
                    'observation', 'test', repeat('b', 64), 'accepted', 'owner', 'ok'
             FROM items RETURNING delivery_id, work_id, content_sha256
         )
         INSERT INTO pm_project_dispatch_guards(
             guard_id, project_id, work_id, delivery_id, work_version, lease_epoch,
             manifest_version, bench_id, kind, content_sha256, active, acquired_at, expires_at
         )
         SELECT gen_random_uuid(), 'demo', work_id, delivery_id, 1, 1, 'v1', 'input', 'test',
                content_sha256, TRUE, now() - interval '2 hours',
                CASE work_id WHEN 'w131' THEN NULL WHEN 'w132' THEN now() + interval '1 hour'
                     ELSE now() - interval '1 hour' END
         FROM deliveries",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();

    let mut busy = f.pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT node_id FROM nodes WHERE node_id = 'busy' FOR UPDATE")
        .fetch_one(&mut *busy)
        .await
        .unwrap();
    sqlx::query(
        "SELECT 1 FROM pm_project_dispatch_guards WHERE expires_at < now()
         ORDER BY guard_id LIMIT 1 FOR UPDATE",
    )
    .fetch_one(&mut *busy)
    .await
    .unwrap();
    let sweep = || tokio::time::timeout(Duration::from_secs(5), f.repo.reclaim_if_leader(1000.0));
    let report = sweep().await.unwrap().unwrap();
    assert!(report.acquired_lock);
    assert_eq!(report.expired_nodes, 0);
    assert_eq!(report.expired_dispatch_guards, 129);
    assert_eq!(sweep().await.unwrap().unwrap().total_reclaimed(), 0);
    busy.rollback().await.unwrap();
    let retried = sweep().await.unwrap().unwrap();
    assert_eq!(retried.expired_nodes, 1);
    assert_eq!(retried.expired_dispatch_guards, 1);
    let (expired, protected): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE NOT active AND release_reason = 'expired'
                                 AND released_at IS NOT NULL),
                count(*) FILTER (WHERE active AND work_id IN ('w131', 'w132'))
         FROM pm_project_dispatch_guards",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!((expired, protected), (130, 2));
    f.finish().await;
}

#[tokio::test]
async fn public_visibility_allows_read_only_browsing_without_write_access() {
    let Some(f) = Fixture::setup("visibility").await else {
        return;
    };
    let created_pub = f
        .run_as(
            "open-lab",
            Some("owner"),
            Action::Create {
                title: "Open Lab".into(),
                members: vec!["a".into()],
                visibility: ProjectVisibility::Public,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        created_pub,
        json!({"project_id":"open-lab","owner_id":"owner","visibility":"public"})
    );
    let created_priv = f
        .run_as(
            "secret-lab",
            Some("owner"),
            Action::Create {
                title: "Secret Lab".into(),
                members: vec!["a".into()],
                visibility: ProjectVisibility::Private,
            },
        )
        .await
        .unwrap();
    assert_eq!(created_priv["visibility"], "private");

    for proj in ["open-lab", "secret-lab"] {
        f.run_as(proj, Some("owner"), binding("input", 0, "v1", true))
            .await
            .unwrap();
        f.run_as(proj, Some("owner"), new_work("experiment", None))
            .await
            .unwrap();
    }
    f.run_as("open-lab", Some("a"), claim(1, 0)).await.unwrap();
    let receipt = f
        .run_as("open-lab", Some("a"), submit(1, 1, "pub-r1", "open report"))
        .await
        .unwrap();
    let delivery_id = receipt["delivery_id"].as_str().unwrap().to_string();
    f.run_as(
        "open-lab",
        Some("owner"),
        review(&delivery_id, 1, Decision::Accepted),
    )
    .await
    .unwrap();

    let page = ProjectPage::new(20, None).unwrap();
    for reader in [None, Some("outsider")] {
        let listed = f.repo.list_projects(reader, &page).await.unwrap();
        assert_eq!(
            listed,
            json!({
                "items": [{
                    "project_id": "open-lab",
                    "owner_id": "owner",
                    "title": "Open Lab",
                    "visibility": "public"
                }],
                "next_after": null
            })
        );
        assert!(listed["items"][0].get("members").is_none());

        let detail = f.run_as("open-lab", reader, Action::Inspect).await.unwrap();
        assert_eq!(detail["visibility"], "public");
        assert!(detail.get("members").is_none());
        let works = f
            .run_as(
                "open-lab",
                reader,
                Action::ListWork {
                    page: ProjectPage::new(20, None).unwrap(),
                    claimable_only: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(works["items"][0]["work_id"], "experiment");
        let work = f
            .run_as("open-lab", reader, Action::Work("experiment".into()))
            .await
            .unwrap();
        assert_eq!(work["status"], "ACCEPTED");
        let deliveries = f
            .run_as("open-lab", reader, submissions(None, false))
            .await
            .unwrap();
        assert_eq!(deliveries["items"][0]["delivery_id"], delivery_id);
        let delivery = f
            .run_as("open-lab", reader, Action::Delivery(delivery_id.clone()))
            .await
            .unwrap();
        assert_eq!(delivery["content"], "open report");

        for op in [
            Action::Inspect,
            available(),
            Action::Work("experiment".into()),
            submissions(None, false),
            Action::Delivery(delivery_id.clone()),
        ] {
            assert_eq!(
                f.run_as("secret-lab", reader, op).await,
                Err(DomainError::NotFound("project_resource_not_found".into()))
            );
        }
    }

    let member_list = f.repo.list_projects(Some("a"), &page).await.unwrap();
    assert_eq!(member_list["items"].as_array().unwrap().len(), 2);

    // Public visibility never grants write access to anonymous or non-member callers.
    let denied = DomainError::Forbidden("named_member_required".into());
    let missing = DomainError::NotFound("project_resource_not_found".into());
    for (reader, expected) in [(None, &denied), (Some("outsider"), &missing)] {
        for op in [
            binding("input", 1, "v2", false),
            new_work("blocked", None),
            claim(1, 1),
            submit(1, 1, "outsider-req", "forged"),
            review(&delivery_id, 1, Decision::NeedsRevision),
        ] {
            let res = f.run_as("open-lab", reader, op).await;
            assert_eq!(res, Err(expected.clone()));
        }
    }
    f.finish().await;
}

#[tokio::test]
async fn delivery_verification_and_acceptance_unlock_dispatch_in_either_order() {
    let Some(f) = Fixture::setup("review_order").await else {
        return;
    };
    let cap = "lean4:l1";
    for (index, project) in ["review-first", "in-flight", "verify-first"]
        .into_iter()
        .enumerate()
    {
        let run = |actor, action| f.run_as(project, Some(actor), action);
        run(
            "owner",
            Action::Create {
                title: "Review order".into(),
                members: vec!["a".into()],
                visibility: ProjectVisibility::Private,
            },
        )
        .await
        .unwrap();
        let Action::Bind(bench, mut binding) = binding("input", 0, "v1", true) else {
            unreachable!()
        };
        binding
            .manifest
            .as_mut()
            .unwrap()
            .delivery_kinds
            .insert("report".into(), json!({"auto_verify_capability": cap}));
        run("owner", Action::Bind(bench, binding)).await.unwrap();
        run("owner", new_work("experiment", None)).await.unwrap();

        // A returned, superseded delivery must never be selected for this work.
        run("a", claim(1, 0)).await.unwrap();
        let old = run("a", submit(1, 1, "r1", "first")).await.unwrap();
        run(
            "owner",
            review(
                old["delivery_id"].as_str().unwrap(),
                1,
                Decision::NeedsRevision,
            ),
        )
        .await
        .unwrap();
        run("a", claim(2, 1)).await.unwrap();
        let current = run("a", submit(2, 2, "r2", "second")).await.unwrap();
        let id = current["delivery_id"].as_str().unwrap();
        let sha = current["content_sha256"].as_str().unwrap();
        let accept = || run("owner", review(id, 2, Decision::Accepted));
        let guard = || {
            run(
                "owner",
                Action::DispatchGuard(
                    "experiment".into(),
                    DispatchGuard {
                        guard_id: format!("00112233-4455-4677-8899-aabbccddee{index:02}"),
                        delivery_id: id.into(),
                        work_version: 2,
                        lease_epoch: 2,
                        manifest_version: "v1".into(),
                        bench_id: "input".into(),
                        kind: "test".into(),
                        content_sha256: sha.into(),
                        evidence_level: None,
                        ttl_secs: None,
                    },
                ),
            )
        };
        let blocked = Err(DomainError::Conflict("dispatch_target_not_current".into()));
        if project == "review-first" {
            accept().await.unwrap();
            assert_eq!(guard().await, blocked);
        }
        let list = |env| {
            f.repo
                .list_active_delivery_verifications(cap, env, Some(project), None, 8)
        };
        assert_eq!(
            f.repo
                .skip_superseded_delivery_verifications(cap, Some(project), None)
                .await
                .unwrap(),
            1
        );
        if project == "review-first" {
            for (capability, scope, tier) in [
                ("lean4:other", project, None),
                (cap, "other-project", None),
                (cap, project, Some("heavy")),
            ] {
                assert!(f
                    .repo
                    .list_active_delivery_verifications(capability, "env", Some(scope), tier, 8)
                    .await
                    .unwrap()
                    .is_empty());
            }
            let toggle = |expected_revision, enabled| {
                Action::Bind(
                    "input".into(),
                    Binding {
                        expected_revision,
                        enabled,
                        manifest: None,
                    },
                )
            };
            run("owner", toggle(1, false)).await.unwrap();
            assert!(list("env").await.unwrap().is_empty());
            run("owner", toggle(2, true)).await.unwrap();
        }
        let candidates = list("env").await.unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].delivery_id, id);
        assert_eq!(candidates[0].dispatch_state, "pending_dispatch");
        f.repo
            .mark_delivery_dispatched(project, id, "env", "req", "{}", sha)
            .await
            .unwrap();
        if project == "in-flight" {
            accept().await.unwrap();
        }
        assert_eq!(guard().await, blocked);
        assert!(list("other-env").await.unwrap().is_empty());
        let polling = list("env").await.unwrap();
        assert_eq!(polling.len(), 1);
        assert_eq!(polling[0].dispatch_state, "dispatched");
        assert_eq!(polling[0].verifier_request_id, "req");
        f.repo
            .record_delivery_verification_outcome(
                project,
                id,
                "completed",
                "verified",
                Some("passed"),
                Some(&json!({"outcome": "passed"})),
            )
            .await
            .unwrap();
        if project == "verify-first" {
            assert_eq!(guard().await, blocked);
            accept().await.unwrap();
        }
        assert!(list("env").await.unwrap().is_empty());
        assert_eq!(guard().await.unwrap()["active"], true);
    }
    f.finish().await;
}

#[tokio::test]
async fn dispatch_guard_ttl_expiry_reclaim_force_release_and_seam05_auto_verify_unlock() {
    let Some(f) = Fixture::setup("guard_ttl").await else {
        return;
    };
    f.init().await;

    // 1. Bind an auto-verified non-Lean bench (`lab725:holdout-check`) allowing
    // `numerical` evidence and without requiring `spec.task_id == work_id`.
    let lab725_bind = Action::Bind(
        "lab725".into(),
        serde_json::from_value(json!({
            "expected_revision": 0,
            "enabled": true,
            "manifest": {
                "schema_version": 1,
                "bench_id": "lab725",
                "version": "v1",
                "display_name": "Lab 725",
                "work_kinds": {"holdout": {}},
                "delivery_kinds": {
                    "patch": {
                        "auto_verify_capability": "lab725:holdout-check",
                        "dispatch_evidence_levels": ["numerical"],
                        "require_spec_task_id_match": false
                    }
                }
            }
        }))
        .unwrap(),
    );
    f.run("owner", lab725_bind).await.unwrap();
    f.run(
        "owner",
        Action::CreateWork(NewWork {
            work_id: "w-725".into(),
            bench_id: "lab725".into(),
            manifest_version: "v1".into(),
            kind: "holdout".into(),
            title: "Holdout patch".into(),
            spec: json!({"problem": "p725"}),
            source: None,
            sources: Vec::new(),
        }),
    )
    .await
    .unwrap();
    f.run(
        "a",
        Action::Claim(
            "w-725".into(),
            Claim {
                work_version: 1,
                expected_epoch: 0,
            },
        ),
    )
    .await
    .unwrap();
    let submitted = f
        .run(
            "a",
            Action::Submit(
                "w-725".into(),
                Submission {
                    work_version: 1,
                    lease_epoch: 1,
                    request_id: "r-725".into(),
                    kind: "patch".into(),
                    input_fingerprint: "fp-725".into(),
                    config_sha256: "c".repeat(64),
                    evidence_level: "numerical".into(),
                    content: "patch body".into(),
                },
            ),
        )
        .await
        .unwrap();
    let d725 = submitted["delivery_id"].as_str().unwrap().to_string();
    let sha725 = submitted["content_sha256"].as_str().unwrap().to_string();
    f.run("owner", review(&d725, 1, Decision::Accepted))
        .await
        .unwrap();

    // Pending auto-verify must block dispatch guard acquisition.
    let g725 = "60112233-4455-4677-8899-aabbccddeeff";
    let make_g725 = |id: &str, ttl: Option<i64>| {
        Action::DispatchGuard(
            "w-725".into(),
            DispatchGuard {
                guard_id: id.into(),
                delivery_id: d725.clone(),
                work_version: 1,
                lease_epoch: 1,
                manifest_version: "v1".into(),
                bench_id: "lab725".into(),
                kind: "holdout".into(),
                content_sha256: sha725.clone(),
                evidence_level: Some("numerical".into()),
                ttl_secs: ttl,
            },
        )
    };
    assert!(matches!(
        f.run("owner", make_g725(g725, Some(120))).await,
        Err(DomainError::Conflict(ref code)) if code == "dispatch_target_not_current"
    ));

    // X02 SEAM-05: non-`lean4:l1` auto-verified capabilities accept
    // `dispatch_state='completed' AND outcome='passed'` even while
    // `verification_status='unverified'`.
    let updated = sqlx::query(
        "UPDATE pm_delivery_verifications
         SET dispatch_state='completed', verification_status='unverified', outcome='passed'
         WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&d725)
    .execute(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(updated.rows_affected(), 1);
    let acquired = f.run("owner", make_g725(g725, Some(120))).await.unwrap();
    assert_eq!(acquired["guard_id"], g725);
    assert_eq!(acquired["active"], true);
    assert!(acquired["expires_at"].is_string());

    // 2. Expiring the guard lets the background reclaimer reap it and clears
    // `active_dispatch_guard` in work::get.
    sqlx::query(
        "UPDATE pm_project_dispatch_guards
         SET expires_at = acquired_at + interval '1 millisecond'
         WHERE guard_id = $1::uuid",
    )
    .bind(g725)
    .execute(f.pool.pool())
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    let report = f.repo.reclaim_if_leader(1000.0).await.unwrap();
    assert!(report.acquired_lock);
    assert_eq!(report.expired_dispatch_guards, 1);
    let (active, reason): (bool, Option<String>) = sqlx::query_as(
        "SELECT active, release_reason FROM pm_project_dispatch_guards WHERE guard_id=$1::uuid",
    )
    .bind(g725)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert!(!active);
    assert_eq!(reason.as_deref(), Some("expired"));
    let work_after_reclaim = f.run("owner", Action::Work("w-725".into())).await.unwrap();
    assert_eq!(work_after_reclaim["active_dispatch_guard"], Value::Null);

    // 3. TTL = 0 (`guard_ttl = None`) acquires an unbounded guard (`expires_at = null`),
    // and non-member host admin can force-release it EVEN during `host_maintenance = 1`.
    let g_unbounded = "61112233-4455-4677-8899-aabbccddeeff";
    let unbounded = f
        .run_as_with_guard_ttl("demo", Some("owner"), make_g725(g_unbounded, None), None)
        .await
        .unwrap();
    assert_eq!(unbounded["guard_id"], g_unbounded);
    assert_eq!(unbounded["expires_at"], Value::Null);

    sqlx::query(
        "INSERT INTO host_maintenance (singleton, enabled, updated_at)
         VALUES (1, 1, 100.0)
         ON CONFLICT (singleton) DO UPDATE SET enabled = 1, updated_at = 100.0",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    let forced = f
        .run_as(
            "demo",
            Some("ops-admin"),
            Action::ForceReleaseDispatchGuard {
                work_id: "w-725".into(),
                guard_id: None,
                reason: "dispatcher crashed mid-flight".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(forced["guard_id"], g_unbounded);
    assert_eq!(forced["active"], false);
    assert_eq!(forced["release_reason"], "admin_force_released");
    assert_eq!(forced["release_note"], "dispatcher crashed mid-flight");
    assert_eq!(f.count("dispatch_guard.force_released").await, 1);

    sqlx::query("UPDATE host_maintenance SET enabled = 0, updated_at = 101.0 WHERE singleton = 1")
        .execute(f.pool.pool())
        .await
        .unwrap();

    // 4. X02 SEAM-05: `lean4:l1` STILL strictly requires `verification_status='verified'`
    // (a row with `dispatch_state='completed', outcome='passed', verification_status='unverified'`
    // MUST be rejected until `verification_status='verified'`).
    let lean_bind = Action::Bind(
        "lean-bench".into(),
        serde_json::from_value(json!({
            "expected_revision": 0,
            "enabled": true,
            "manifest": {
                "schema_version": 1,
                "bench_id": "lean-bench",
                "version": "v1",
                "display_name": "Lean Bench",
                "work_kinds": {"proof": {}},
                "delivery_kinds": {
                    "lean_proof": {
                        "auto_verify_capability": "lean4:l1"
                    }
                }
            }
        }))
        .unwrap(),
    );
    f.run("owner", lean_bind).await.unwrap();
    f.run(
        "owner",
        Action::CreateWork(NewWork {
            work_id: "w-lean".into(),
            bench_id: "lean-bench".into(),
            manifest_version: "v1".into(),
            kind: "proof".into(),
            title: "Lean proof".into(),
            spec: json!({"task_id": "w-lean"}),
            source: None,
            sources: Vec::new(),
        }),
    )
    .await
    .unwrap();
    f.run(
        "a",
        Action::Claim(
            "w-lean".into(),
            Claim {
                work_version: 1,
                expected_epoch: 0,
            },
        ),
    )
    .await
    .unwrap();
    let lean_sub = f
        .run(
            "a",
            Action::Submit(
                "w-lean".into(),
                Submission {
                    work_version: 1,
                    lease_epoch: 1,
                    request_id: "r-lean".into(),
                    kind: "lean_proof".into(),
                    input_fingerprint: "fp-lean".into(),
                    config_sha256: "d".repeat(64),
                    evidence_level: "l1_verified".into(),
                    content: "theorem t : True := trivial".into(),
                },
            ),
        )
        .await
        .unwrap();
    let d_lean = lean_sub["delivery_id"].as_str().unwrap().to_string();
    let sha_lean = lean_sub["content_sha256"].as_str().unwrap().to_string();
    f.run("owner", review(&d_lean, 1, Decision::Accepted))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE pm_delivery_verifications
         SET dispatch_state='completed', verification_status='unverified', outcome='passed'
         WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&d_lean)
    .execute(f.pool.pool())
    .await
    .unwrap();
    let make_lean_guard = |id: &str| {
        Action::DispatchGuard(
            "w-lean".into(),
            DispatchGuard {
                guard_id: id.into(),
                delivery_id: d_lean.clone(),
                work_version: 1,
                lease_epoch: 1,
                manifest_version: "v1".into(),
                bench_id: "lean-bench".into(),
                kind: "proof".into(),
                content_sha256: sha_lean.clone(),
                evidence_level: None,
                ttl_secs: Some(300),
            },
        )
    };
    assert!(matches!(
        f.run("owner", make_lean_guard("62112233-4455-4677-8899-aabbccddeeff")).await,
        Err(DomainError::Conflict(ref code)) if code == "dispatch_target_not_current"
    ));
    sqlx::query(
        "UPDATE pm_delivery_verifications
         SET verification_status='verified'
         WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&d_lean)
    .execute(f.pool.pool())
    .await
    .unwrap();
    let lean_ok = f
        .run(
            "owner",
            make_lean_guard("62112233-4455-4677-8899-aabbccddeeff"),
        )
        .await
        .unwrap();
    assert_eq!(lean_ok["active"], true);
    f.finish().await;
}
