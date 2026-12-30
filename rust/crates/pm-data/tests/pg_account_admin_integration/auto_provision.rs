use super::*;

pub(super) async fn check_auto_provision_edge_cases(pool: &PgPoolHandle, repo: &PgRepositories) {
    let db = pool.pool();
    // Colliding login falls back deterministically to `gh-{github_id}`.
    repo.create_github_session("sess-collide", 9010, "EULER-GH", &[], true, 3000.0, 6000.0)
        .await
        .unwrap();
    let collided: (String, String) =
        sqlx::query_as("SELECT member_id, roles FROM github_members WHERE github_id = 9010")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(collided.0, "gh-9010");
    assert_eq!(collided.1, r#"["draft_verifier","prover"]"#);

    // Invalid / overlong login also falls back to `gh-{github_id}`.
    repo.create_github_session(
        "sess-invalid",
        9011,
        "-bad-login",
        &[],
        true,
        3000.0,
        6000.0,
    )
    .await
    .unwrap();
    let invalid_id: String =
        sqlx::query_scalar("SELECT member_id FROM github_members WHERE github_id = 9011")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(invalid_id, "gh-9011");

    // Reserved static member name also falls back to `gh-{github_id}`.
    repo.create_github_session(
        "sess-reserved",
        9012,
        "ReservedStatic",
        &["reservedstatic".into()],
        true,
        3000.0,
        6000.0,
    )
    .await
    .unwrap();
    let reserved_id: String =
        sqlx::query_scalar("SELECT member_id FROM github_members WHERE github_id = 9012")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(reserved_id, "gh-9012");

    // Admin-removed row (`roles = '[]'`) must never be re-enabled by re-login.
    sqlx::query(
        "INSERT INTO github_members(github_id, login, member_id, roles, joined_at)
         VALUES (9013, 'removed-gh', 'removed-gh', '[]', 2999.0)",
    )
    .execute(db)
    .await
    .unwrap();
    repo.create_github_session(
        "sess-removed",
        9013,
        "removed-gh",
        &[],
        true,
        3001.0,
        6000.0,
    )
    .await
    .unwrap();
    let removed_roles: String =
        sqlx::query_scalar("SELECT roles FROM github_members WHERE github_id = 9013")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(removed_roles, "[]");

    // Existing custom / demoted roles stay intact on re-login; login handle refreshes.
    sqlx::query(
        "INSERT INTO github_members(github_id, login, member_id, roles, joined_at)
         VALUES (9014, 'old-handle', 'Demoted', '[\"prover\"]', 2999.0)",
    )
    .execute(db)
    .await
    .unwrap();
    repo.create_github_session(
        "sess-demoted",
        9014,
        "new-handle",
        &[],
        true,
        3002.0,
        6000.0,
    )
    .await
    .unwrap();
    let demoted: (String, String, String) =
        sqlx::query_as("SELECT login, member_id, roles FROM github_members WHERE github_id = 9014")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(
        demoted,
        (
            "new-handle".into(),
            "Demoted".into(),
            r#"["prover"]"#.into()
        )
    );

    // When open_registration is disabled, brand-new GitHub users must NOT be auto-provisioned,
    // while existing members still refresh their login handle.
    repo.create_github_session(
        "sess-closed",
        9015,
        "blocked-gh",
        &[],
        false,
        3003.0,
        6000.0,
    )
    .await
    .unwrap();
    let blocked: Option<String> =
        sqlx::query_scalar("SELECT member_id FROM github_members WHERE github_id = 9015")
            .fetch_optional(db)
            .await
            .unwrap();
    assert!(blocked.is_none());
    assert!(repo
        .provision_device_member(9015, "blocked-gh", &[], false, 3004.0)
        .await
        .unwrap()
        .is_none());
    let existing_device = repo
        .provision_device_member(9014, "refreshed-handle", &[], false, 3005.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(existing_device.0, "Demoted");
    let refreshed_login: String =
        sqlx::query_scalar("SELECT login FROM github_members WHERE github_id = 9014")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(refreshed_login, "refreshed-handle");

    // Revoking a secondary/draft_verifier PAT must not clear sibling PAT's prover_instances,
    // leased nodes, or active contribution sessions.
    let pat_a = InsertPatParams {
        token_id: "pat_multi_a".into(),
        token_hash: "tok_hash_multi_a".into(),
        token_hint: "pmt_a...aaaa".into(),
        label: "prover-primary".into(),
        member_id: "Demoted".into(),
        role: "prover".into(),
        roles: vec!["prover".into()],
        created_by: "Demoted".into(),
        created_at: 3010.0,
        expires_at: None,
    };
    let pat_b = InsertPatParams {
        token_id: "pat_multi_b".into(),
        token_hash: "tok_hash_multi_b".into(),
        token_hint: "pmt_b...bbbb".into(),
        label: "prover-extra".into(),
        member_id: "Demoted".into(),
        role: "prover".into(),
        roles: vec!["prover".into()],
        created_by: "Demoted".into(),
        created_at: 3011.0,
        expires_at: None,
    };
    let pat_v = InsertPatParams {
        token_id: "pat_multi_v".into(),
        token_hash: "tok_hash_multi_v".into(),
        token_hint: "pmt_v...vvvv".into(),
        label: "verifier".into(),
        member_id: "Demoted".into(),
        role: "draft_verifier".into(),
        roles: vec!["draft_verifier".into()],
        created_by: "Demoted".into(),
        created_at: 3012.0,
        expires_at: None,
    };
    repo.create_member_token(&pat_a, 20).await.unwrap();
    repo.create_member_token(&pat_b, 20).await.unwrap();
    repo.create_member_token(&pat_v, 20).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO prover_instances(member_id, slot, agent_id, enabled, session_hash, issuer_hash, last_seen_at)
         VALUES ('Demoted', 1, 'Demoted:1', 1, 'sess_a', 'tok_hash_multi_a', 3012.0);
         INSERT INTO nodes(node_id, task_id, statement, imports, status, claimed_by, lease_expires_at)
         VALUES ('multi-pat-node', 'revoke-task', 'True', '[]', 'LEASED', 'Demoted:1', 4000);
         INSERT INTO contribution_sessions(task_id, node_id, agent_id, member_key, started_at, last_activity_at)
         VALUES ('revoke-task', 'multi-pat-node', 'Demoted:1', 'Demoted', 3012.0, 3013.0);",
    )
    .execute(db)
    .await
    .unwrap();
    // Revoke unused duplicate prover PAT B and draft_verifier PAT V.
    repo.revoke_own_member_token("Demoted", "pat_multi_b", 3015.0)
        .await
        .unwrap();
    repo.revoke_own_member_token("Demoted", "pat_multi_v", 3016.0)
        .await
        .unwrap();
    let intact_inst: Option<String> = sqlx::query_scalar(
        "SELECT session_hash FROM prover_instances WHERE member_id = 'Demoted' AND slot = 1",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(intact_inst.as_deref(), Some("sess_a"));
    let intact_node: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'multi-pat-node'")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(intact_node, "LEASED");
    let intact_session: String = sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions WHERE node_id = 'multi-pat-node'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(intact_session, "ACTIVE");
    // Revoking primary PAT A clears its attached prover_instance and releases its lease/session.
    repo.revoke_own_member_token("Demoted", "pat_multi_a", 3020.0)
        .await
        .unwrap();
    let cleared_inst: Option<String> = sqlx::query_scalar(
        "SELECT session_hash FROM prover_instances WHERE member_id = 'Demoted' AND slot = 1",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert!(cleared_inst.is_none());
    let released_node: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'multi-pat-node'")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(released_node, "OPEN");
}
