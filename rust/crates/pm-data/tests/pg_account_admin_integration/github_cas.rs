//! PostgreSQL integration tests for `POST /api/admin/github` CAS, last-admin
//! lockout guard, malformed-JSON resilience (`pm_json_extract_jsonb`), and
//! concurrent advisory-lock serialization (`C-007` / `SEAM-02`).

use super::*;

pub(super) async fn check_github_cas_and_last_admin(pool: &PgPoolHandle, repo: &PgRepositories) {
    let db = pool.pool();
    sqlx::query("DELETE FROM github_sessions WHERE github_id IN (8101, 8102, 8103)")
        .execute(db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM github_members WHERE github_id IN (8101, 8102, 8103)")
        .execute(db)
        .await
        .unwrap();

    // Seed 1 sole active admin (8101) + 1 malformed-JSON non-admin row (8103) to prove
    // `pm_json_extract_jsonb` never crashes with PG 22P02 on `[broken`.
    sqlx::query(
        "INSERT INTO github_members(github_id, login, member_id, roles, joined_at)
         VALUES (8101, 'sole-admin', 'SoleAdmin', '[\"admin\"]', 100.0),
                (8103, 'corrupt-row', 'CorruptRow', '[broken', 100.0)",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO github_sessions(session_hash, github_id, login, expires_at)
         VALUES ('sess-sole-admin', 8101, 'sole-admin', 99999.0)",
    )
    .execute(db)
    .await
    .unwrap();

    // 1. List succeeds with JSON arrays (corrupt `[broken` safely projected to `[]`).
    let list_view = repo
        .manage_github(GitHubManagement::List, 5100.0)
        .await
        .unwrap();
    let members = list_view["members"].as_array().unwrap();
    let sole_row = members.iter().find(|m| m["github_id"] == 8101).unwrap();
    assert_eq!(sole_row["roles"], serde_json::json!(["admin"]));
    let corrupt_row = members.iter().find(|m| m["github_id"] == 8103).unwrap();
    assert_eq!(corrupt_row["roles"], serde_json::json!([]));

    // 2. CAS mismatch returns Conflict and MUST NOT mutate roles or delete github_sessions.
    let cas_err = repo
        .manage_github(
            GitHubManagement::Membership {
                uid: 8101,
                roles: None,
                expected_roles: Some(vec!["prover".into()]),
            },
            5101.0,
        )
        .await
        .unwrap_err();
    assert!(matches!(cas_err, DataError::Conflict(_)));
    let sess_alive: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM github_sessions WHERE github_id = 8101")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(sess_alive, 1, "CAS 409 must not delete github_sessions");

    // 3. Removing or demoting the sole active admin returns Conflict and keeps session intact.
    for target_roles in [None, Some(vec!["planner".to_string()])] {
        let lockout = repo
            .manage_github(
                GitHubManagement::Membership {
                    uid: 8101,
                    roles: target_roles,
                    expected_roles: Some(vec!["admin".into()]),
                },
                5102.0,
            )
            .await
            .unwrap_err();
        assert!(matches!(lockout, DataError::Conflict(_)));
    }
    let sess_still_alive: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM github_sessions WHERE github_id = 8101")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(
        sess_still_alive, 1,
        "last-admin 409 must not delete github_sessions"
    );

    // 4. Add second admin (8102), then race concurrent demotions of both admins:
    // schema-scoped `pm_github_members_admin` advisory lock ensures exactly 1 succeeds and 1 gets 409.
    sqlx::query(
        "INSERT INTO github_members(github_id, login, member_id, roles, joined_at)
         VALUES (8102, 'second-admin', 'SecondAdmin', '[\"admin\"]', 101.0)",
    )
    .execute(db)
    .await
    .unwrap();
    let (r1, r2) = tokio::join!(
        repo.manage_github(
            GitHubManagement::Membership {
                uid: 8101,
                roles: Some(vec!["planner".into()]),
                expected_roles: Some(vec!["admin".into()]),
            },
            5105.0,
        ),
        repo.manage_github(
            GitHubManagement::Membership {
                uid: 8102,
                roles: Some(vec!["planner".into()]),
                expected_roles: Some(vec!["admin".into()]),
            },
            5105.0,
        ),
    );
    let ok_count = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
    let conflict_count = usize::from(matches!(r1, Err(DataError::Conflict(_))))
        + usize::from(matches!(r2, Err(DataError::Conflict(_))));
    assert_eq!(ok_count, 1, "exactly one admin demotion must succeed");
    assert_eq!(
        conflict_count, 1,
        "the other concurrent admin demotion must receive 409 Conflict"
    );

    sqlx::query("DELETE FROM github_sessions WHERE github_id IN (8101, 8102, 8103)")
        .execute(db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM github_members WHERE github_id IN (8101, 8102, 8103)")
        .execute(db)
        .await
        .unwrap();
}
