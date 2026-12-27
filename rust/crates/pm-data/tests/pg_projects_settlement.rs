//! PG16 integration tests for `ProjectAction::Roster` (`SEAM-05`) and
//! `ProjectAction::RecordSettlement` (`DEC-07` Option A, `C-043`).

use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories, ProjectRepository};
use pm_domain::{
    projects::{ProjectAction as Action, ProjectVisibility, SettlementEvent},
    DomainError,
};
use serde_json::{json, Value};
use std::{env, time::Duration};

#[path = "common/test_schema.rs"]
mod test_schema;

struct SettlementFixture {
    dsn: String,
    schema: String,
    pool: PgPoolHandle,
    repo: PgRepositories,
}

impl SettlementFixture {
    async fn setup(label: &str) -> Option<Self> {
        let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
            assert_ne!(
                env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
                Ok("1"),
                "set PROOFMESH_DATABASE_URL"
            );
            eprintln!("skipping PG project settlement contract (no test database configured)");
            return None;
        };
        let prefix = format!("projects_{label}");
        let schema = test_schema::create_and_migrate(&dsn, &prefix).await;
        let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
            .await
            .unwrap();
        let repo = PgRepositories::new(pool.clone());
        Some(Self {
            dsn,
            schema,
            pool,
            repo,
        })
    }

    async fn run_as(
        &self,
        project: &str,
        actor: Option<&str>,
        op: Action,
    ) -> Result<Value, DomainError> {
        op.validate(project)?;
        self.repo
            .project_action(
                project,
                actor,
                &op,
                Duration::from_secs(600),
                Some(Duration::from_secs(1800)),
            )
            .await
    }

    async fn run(&self, actor: &str, op: Action) -> Result<Value, DomainError> {
        self.run_as("demo", Some(actor), op).await
    }

    async fn finish(self) {
        self.pool.close().await;
        test_schema::drop(&self.dsn, &self.schema).await;
    }
}

#[tokio::test]
async fn project_roster_enforces_authenticated_membership_and_case_insensitive_join() {
    let Some(f) = SettlementFixture::setup("roster").await else {
        return;
    };
    f.run_as(
        "pub-roster",
        Some("Owner"),
        Action::Create {
            title: "Public Roster Project".into(),
            members: vec!["Ada".into(), "bob".into()],
            visibility: ProjectVisibility::Public,
        },
    )
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO github_members(github_id, login, member_id, roles, joined_at)
         VALUES
           (101, 'owner-gh', 'owner', '[\"prover\"]', 1.0),
           (102, 'ada-gh', 'ADA', '[\"prover\"]', 1.0),
           (103, 'outsider-gh', 'Outsider', '[\"prover\"]', 1.0)",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();

    // Public project allows anonymous Inspect, but Roster MUST reject anonymous
    // callers even when `visibility = 'public'` (`SEAM-05`), and return 404 for
    // unknown projects.
    assert!(f.run_as("pub-roster", None, Action::Inspect).await.is_ok());
    assert!(matches!(
        f.run_as("pub-roster", None, Action::Roster).await,
        Err(DomainError::Forbidden(ref code)) if code == "named_member_required"
    ));
    assert!(matches!(
        f.run_as("no-such-project", Some("host_admin"), Action::Roster)
            .await,
        Err(DomainError::NotFound(ref code)) if code == "project_resource_not_found"
    ));

    // Host-admin actors (both unnamed service tokens mapped to `"host_admin"`
    // and named admins not listed on the project) resolve linked GitHub rows
    // matched case-insensitively (`LOWER(member_id)`) ordered by `github_id ASC`,
    // omitting non-members (`Outsider`) and unlinked members (`bob`).
    let expected = json!({
        "project_id": "pub-roster",
        "members": [
            {"member_id": "owner", "github_id": 101, "login": "owner-gh"},
            {"member_id": "ADA", "github_id": 102, "login": "ada-gh"}
        ]
    });
    assert_eq!(
        f.run_as("pub-roster", Some("host_admin"), Action::Roster)
            .await
            .unwrap(),
        expected
    );
    assert_eq!(
        f.run_as("pub-roster", Some("ops-admin"), Action::Roster)
            .await
            .unwrap(),
        expected
    );

    f.finish().await;
}

#[tokio::test]
async fn project_settlements_idempotent_replay_conflicts_and_reversals() {
    let Some(f) = SettlementFixture::setup("settlements").await else {
        return;
    };
    f.run(
        "owner",
        Action::Create {
            title: "Demo".into(),
            members: vec!["ada".into(), "b".into()],
            visibility: ProjectVisibility::Private,
        },
    )
    .await
    .unwrap();

    let pass_event = SettlementEvent {
        event_id: "evt-pass-1".into(),
        source: "problem_pass".into(),
        member_id: "Ada".into(),
        subject: "goldbach:L-demo".into(),
        points: 12.5,
        ratio_snapshot: Some(0.5),
        reversal_of: None,
        idempotency_key: "goldbach:sub-1:settle:Ada".into(),
        created_at: 1_700_000_000.0,
    };

    // Anonymous callers and unknown projects are rejected.
    assert!(matches!(
        f.run_as("demo", None, Action::RecordSettlement(pass_event.clone()))
            .await,
        Err(DomainError::Forbidden(ref code)) if code == "named_member_required"
    ));
    assert!(matches!(
        f.run_as(
            "no-such-project",
            Some("host_admin"),
            Action::RecordSettlement(pass_event.clone()),
        )
        .await,
        Err(DomainError::NotFound(ref code)) if code == "project_resource_not_found"
    ));

    // Non-project `ev.member_id` is rejected even for a host-admin actor.
    let outsider_event = SettlementEvent {
        event_id: "evt-outsider-1".into(),
        member_id: "Outsider".into(),
        idempotency_key: "goldbach:sub-1:settle:Outsider".into(),
        ..pass_event.clone()
    };
    assert!(matches!(
        f.run("host_admin", Action::RecordSettlement(outsider_event))
            .await,
        Err(DomainError::Forbidden(ref code)) if code == "settlement_member_not_in_project"
    ));

    // Initial insert by host-admin service token (`"host_admin"`, not a project
    // member/owner) succeeds for project member `"Ada"` (matched case-insensitively
    // against `"ada"`) with `deduplicated: false`.
    let inserted = f
        .run("host_admin", Action::RecordSettlement(pass_event.clone()))
        .await
        .unwrap();
    assert_eq!(
        inserted,
        json!({
            "event_id": "evt-pass-1",
            "idempotency_key": "goldbach:sub-1:settle:Ada",
            "deduplicated": false
        })
    );

    // Project owner (`owner_id = "owner"`) can also be settled case-insensitively
    // by a host-admin service token (`"host_admin"`).
    let owner_event = SettlementEvent {
        event_id: "evt-owner-1".into(),
        source: "problem_pass".into(),
        member_id: "OWNER".into(),
        subject: "goldbach:L-owner".into(),
        points: 5.0,
        ratio_snapshot: None,
        reversal_of: None,
        idempotency_key: "goldbach:sub-owner:settle:OWNER".into(),
        created_at: 1_700_000_001.0,
    };
    let owner_inserted = f
        .run("host_admin", Action::RecordSettlement(owner_event))
        .await
        .unwrap();
    assert_eq!(owner_inserted["deduplicated"], false);

    // Identical replay by a named host admin (`"ops-admin"`) returns
    // `deduplicated: true` without hitting `internal_score_events_pkey`.
    let replayed = f
        .run("ops-admin", Action::RecordSettlement(pass_event.clone()))
        .await
        .unwrap();
    assert_eq!(
        replayed,
        json!({
            "event_id": "evt-pass-1",
            "idempotency_key": "goldbach:sub-1:settle:Ada",
            "deduplicated": true
        })
    );

    // Same `idempotency_key` with mismatched payload -> 409 conflict.
    let mut bad_points = pass_event.clone();
    bad_points.points = 99.0;
    assert!(matches!(
        f.run("owner", Action::RecordSettlement(bad_points)).await,
        Err(DomainError::Conflict(ref code)) if code == "settlement_idempotency_conflict"
    ));

    // Colliding `event_id` with a different `idempotency_key` -> 409 conflict
    // (must NOT bubble up raw SQLSTATE 23505 as `concurrent_change`).
    let mut colliding_id = pass_event.clone();
    colliding_id.idempotency_key = "goldbach:sub-other:settle:Ada".into();
    assert!(matches!(
        f.run("owner", Action::RecordSettlement(colliding_id)).await,
        Err(DomainError::Conflict(ref code)) if code == "settlement_idempotency_conflict"
    ));

    // Invalid reversal (points outside epsilon) -> 409.
    let bad_rev = SettlementEvent {
        event_id: "evt-rev-bad".into(),
        source: "reversal".into(),
        member_id: "Ada".into(),
        subject: "goldbach:L-demo".into(),
        points: -10.0,
        ratio_snapshot: None,
        reversal_of: Some("evt-pass-1".into()),
        idempotency_key: "goldbach:sub-1:reverse-bad:Ada".into(),
        created_at: 1_700_000_005.0,
    };
    assert!(matches!(
        f.run("owner", Action::RecordSettlement(bad_rev)).await,
        Err(DomainError::Conflict(ref code)) if code == "invalid_settlement_reversal"
    ));

    // Valid reversal within IEEE-754 epsilon binds exact `-orig_points` so
    // migration `0012`'s `o.points = -$3` trigger succeeds.
    let rev_event = SettlementEvent {
        event_id: "evt-rev-1".into(),
        source: "reversal".into(),
        member_id: "Ada".into(),
        subject: "goldbach:L-demo".into(),
        points: -12.5 + 1e-12,
        ratio_snapshot: None,
        reversal_of: Some("evt-pass-1".into()),
        idempotency_key: "goldbach:sub-1:reverse:Ada".into(),
        created_at: 1_700_000_010.0,
    };
    let rev_inserted = f
        .run("owner", Action::RecordSettlement(rev_event.clone()))
        .await
        .unwrap();
    assert_eq!(
        rev_inserted,
        json!({
            "event_id": "evt-rev-1",
            "idempotency_key": "goldbach:sub-1:reverse:Ada",
            "deduplicated": false
        })
    );

    // Identical reversal replay (same `event_id` + `idempotency_key` +
    // `reversal_of`) returns `deduplicated: true`.
    let rev_replayed = f
        .run("owner", Action::RecordSettlement(rev_event.clone()))
        .await
        .unwrap();
    assert_eq!(
        rev_replayed,
        json!({
            "event_id": "evt-rev-1",
            "idempotency_key": "goldbach:sub-1:reverse:Ada",
            "deduplicated": true
        })
    );

    // Second distinct reversal of the same `reversal_of` collides on partial
    // unique index `internal_score_events_one_reversal` -> 409 conflict.
    let dup_rev = SettlementEvent {
        event_id: "evt-rev-2".into(),
        idempotency_key: "goldbach:sub-1:reverse-2:Ada".into(),
        ..rev_event
    };
    assert!(matches!(
        f.run("owner", Action::RecordSettlement(dup_rev)).await,
        Err(DomainError::Conflict(ref code)) if code == "settlement_idempotency_conflict"
    ));

    // Verify ledger contains exactly the two rows and exact `-orig_points` sum.
    let (row_count, net_points): (i64, f64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(points), 0.0)
         FROM internal_score_events
         WHERE member_id = 'Ada'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(row_count, 2);
    assert_eq!(net_points, 0.0);

    // Cross-project reversal targeting a non-project member's score event is rejected.
    f.run_as(
        "other-proj",
        Some("other-owner"),
        Action::Create {
            title: "Other".into(),
            members: vec!["charlie".into()],
            visibility: ProjectVisibility::Private,
        },
    )
    .await
    .unwrap();
    let charlie_pass = SettlementEvent {
        event_id: "evt-charlie-1".into(),
        source: "problem_pass".into(),
        member_id: "Charlie".into(),
        subject: "other:L-1".into(),
        points: 20.0,
        ratio_snapshot: None,
        reversal_of: None,
        idempotency_key: "other:sub-1:settle:Charlie".into(),
        created_at: 1_700_000_020.0,
    };
    f.run_as(
        "other-proj",
        Some("host_admin"),
        Action::RecordSettlement(charlie_pass),
    )
    .await
    .unwrap();

    // Reversing Charlie's event under `demo` with `member_id = "Charlie"` fails
    // project membership scoping (`settlement_member_not_in_project`).
    let cross_rev_outsider = SettlementEvent {
        event_id: "evt-cross-rev-1".into(),
        source: "reversal".into(),
        member_id: "Charlie".into(),
        subject: "other:L-1".into(),
        points: -20.0,
        ratio_snapshot: None,
        reversal_of: Some("evt-charlie-1".into()),
        idempotency_key: "demo:cross-rev:Charlie".into(),
        created_at: 1_700_000_025.0,
    };
    assert!(matches!(
        f.run("host_admin", Action::RecordSettlement(cross_rev_outsider))
            .await,
        Err(DomainError::Forbidden(ref code)) if code == "settlement_member_not_in_project"
    ));

    // Reversing Charlie's event under `demo` with `demo` member `"Ada"` fails
    // reversal member matching (`invalid_settlement_reversal`).
    let cross_rev_member_mismatch = SettlementEvent {
        event_id: "evt-cross-rev-2".into(),
        source: "reversal".into(),
        member_id: "Ada".into(),
        subject: "other:L-1".into(),
        points: -20.0,
        ratio_snapshot: None,
        reversal_of: Some("evt-charlie-1".into()),
        idempotency_key: "demo:cross-rev:Ada".into(),
        created_at: 1_700_000_026.0,
    };
    assert!(matches!(
        f.run(
            "host_admin",
            Action::RecordSettlement(cross_rev_member_mismatch)
        )
        .await,
        Err(DomainError::Conflict(ref code)) if code == "invalid_settlement_reversal"
    ));

    // Charlie's score event remains untouched.
    let (charlie_rows, charlie_net): (i64, f64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(points), 0.0)
         FROM internal_score_events
         WHERE member_id = 'Charlie'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(charlie_rows, 1);
    assert_eq!(charlie_net, 20.0);

    f.finish().await;
}
