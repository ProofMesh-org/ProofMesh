use super::*;

/// C-046 / DEC-03 Option A: quarantining a worker demotes ALL active
/// `trusted_verifier` PATs for the member AND `github_members.roles` (no
/// multi-PAT `still_has_trusted` bypass), and resolves owners both via
/// pre-revoked PAT hashes and via case-insensitive `member_id_hint`.
pub(super) async fn check_quarantine_multi_pat_and_member_hint(
    pool: &PgPoolHandle,
    repo: &PgRepositories,
) {
    let db = pool.pool();
    sqlx::query(
        r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
           VALUES (9877,'multi-quar-gh','MultiQuar','["prover","trusted_verifier"]',4000),
                  (9878,'hint-quar-gh','HintQuar','["prover","trusted_verifier"]',4000)"#,
    )
    .execute(db)
    .await
    .unwrap();
    for (tid, hash, member) in [
        ("pat_q1", "q1hash0000001", "MultiQuar"),
        ("pat_q2", "q2hash0000002", "MultiQuar"),
        ("pat_h_revoked", "h1hash0000001", "HintQuar"),
        ("pat_h_active", "h2hash0000002", "HintQuar"),
    ] {
        repo.create_member_token(
            &InsertPatParams {
                token_id: tid.into(),
                token_hash: hash.into(),
                token_hint: format!("pmt_{tid}"),
                member_id: member.into(),
                role: "prover".into(),
                roles: vec!["prover".into(), "trusted_verifier".into()],
                label: tid.into(),
                created_by: member.into(),
                created_at: 4001.0,
                expires_at: None,
            },
            PAT_MAX_ACTIVE_PER_MEMBER,
        )
        .await
        .unwrap();
    }

    // 1. Multi-PAT bypass eliminated: catching `pat_q1` demotes BOTH `pat_q1` and `pat_q2`
    //    AND strips `trusted_verifier` from `github_members.roles`.
    let demoted = repo
        .demote_tokens_for_quarantined_worker("draft-q1hash000000", None, 4005.0)
        .await
        .unwrap();
    assert_eq!(demoted, 2);
    for tid in ["pat_q1", "pat_q2"] {
        let tok = repo.get_member_token(tid, 4005.0).await.unwrap().unwrap();
        assert!(tok.roles.iter().any(|r| r == "draft_verifier"));
        assert!(!tok.roles.iter().any(|r| r == "trusted_verifier"));
    }
    let multi_roles: String =
        sqlx::query_scalar("SELECT roles FROM github_members WHERE github_id = 9877")
            .fetch_one(db)
            .await
            .unwrap();
    assert!(multi_roles.contains("draft_verifier"));
    assert!(!multi_roles.contains("trusted_verifier"));

    // 2. Pre-revoking `pat_h_revoked` does not shield `pat_h_active`; both `member_id_hint`
    //    fallback (case-insensitive) and pre-revoked worker_id matching demote member-wide.
    repo.revoke_own_member_token("HintQuar", "pat_h_revoked", 4006.0)
        .await
        .unwrap();
    let demoted_hint = repo
        .demote_tokens_for_quarantined_worker("draft-unmatched000", Some("hintquar"), 4010.0)
        .await
        .unwrap();
    assert_eq!(demoted_hint, 1);
    let after_hint = repo
        .get_member_token("pat_h_active", 4010.0)
        .await
        .unwrap()
        .unwrap();
    assert!(after_hint.roles.iter().any(|r| r == "draft_verifier"));
    assert!(!after_hint.roles.iter().any(|r| r == "trusted_verifier"));
    let hint_roles: String =
        sqlx::query_scalar("SELECT roles FROM github_members WHERE github_id = 9878")
            .fetch_one(db)
            .await
            .unwrap();
    assert!(hint_roles.contains("draft_verifier"));
    assert!(!hint_roles.contains("trusted_verifier"));

    // Re-promote `pat_h_active` and verify matching via pre-revoked `pat_h_revoked`'s worker_id
    // (without `member_id_hint`) still demotes sibling active `pat_h_active` + `github_members`.
    repo.set_member_token_trusted("pat_h_active", true, 4015.0)
        .await
        .unwrap();
    let demoted_via_revoked = repo
        .demote_tokens_for_quarantined_worker("draft-h1hash000000", None, 4020.0)
        .await
        .unwrap();
    assert_eq!(demoted_via_revoked, 1);
    let after_revoked = repo
        .get_member_token("pat_h_active", 4020.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!after_revoked.roles.iter().any(|r| r == "trusted_verifier"));
}

// #1031: the GitHub admin view lists explicit member columns only (no
// whole-row to_jsonb), so a column added to github_members later is not leaked.
pub(super) async fn check_github_admin_view(pool: &PgPoolHandle, repo: &PgRepositories) {
    sqlx::query("ALTER TABLE github_members ADD COLUMN internal_note TEXT DEFAULT 'secret'")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO github_members(github_id,login,member_id,roles,joined_at) \
         VALUES(1031,'view-gh','ViewMember','[\"prover\"]',10)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let view = repo
        .manage_github(GitHubManagement::List, 5000.0)
        .await
        .unwrap();
    let members = view["members"].as_array().unwrap();
    assert!(!members.is_empty());
    for member in members {
        let mut keys: Vec<&str> = member
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["github_id", "joined_at", "login", "member_id", "roles"]
        );
    }
    let row = members.iter().find(|m| m["github_id"] == 1031).unwrap();
    assert_eq!(row["member_id"], "ViewMember");
    assert_eq!(row["roles"], serde_json::json!(["prover"]));
    assert_eq!(view["member_search"], true);
    sqlx::query(
        "INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
         SELECT 100000 + i, 'batch-' || i, 'BatchUser' || i, '[]', 10
         FROM generate_series(1,1001) i",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let page = repo
        .manage_github(
            GitHubManagement::Search {
                query: "@BATCH-".into(),
                offset: 1000,
                uid: None,
            },
            5000.0,
        )
        .await
        .unwrap();
    assert_eq!(page["total"], 1001);
    assert_eq!(page["members"][0]["github_id"], 101001);
    assert!(page["members"][0].get("internal_note").is_none());
    sqlx::query("ALTER TABLE github_members DROP COLUMN internal_note")
        .execute(pool.pool())
        .await
        .unwrap();
}
