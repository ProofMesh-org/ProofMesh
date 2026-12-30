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

#[path = "../common/test_schema.rs"]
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

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("visibility.rs");
include!("work_lifecycle.rs");
include!("dispatch_guards.rs");
include!("delivery_verification.rs");
include!("guard_reclamation.rs");
